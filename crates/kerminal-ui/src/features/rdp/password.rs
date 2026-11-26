//! 一次性认证输入：窗口内只持有有界、可清零的密码缓冲。
//!
//! @author kongweiguang

use std::ops::Range;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::{
    Bounds, Context, ElementInputHandler, EntityInputHandler, EventEmitter, FocusHandle,
    IntoElement, KeyDownEvent, Pixels, Point, Render, UTF16Selection, Window, canvas,
    component::ActiveTheme as _, div, prelude::*, rems,
};
use zeroize::{Zeroize, Zeroizing};

const MAX_PASSWORD_BYTES: usize = 4096;

#[cfg(test)]
#[path = "../../../tests/unit/rdp_password.rs"]
mod tests;

/// 明确的提交事件使父视图复用按钮的重试流程，不在输入控件中持有会话。
#[derive(Clone, Copy)]
pub(super) struct RdpPasswordSubmit;

impl EventEmitter<RdpPasswordSubmit> for RdpPasswordInput {}

/// 避免通用输入组件保留撤销历史或未清零的字符串副本。
pub(super) struct RdpPasswordInput {
    bytes: Zeroizing<Vec<u8>>,
    focus: FocusHandle,
    marked: bool,
}

impl RdpPasswordInput {
    /// 一次分配足够的空间，避免密码增长时旧分配被直接释放。
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        Self {
            bytes: Zeroizing::new(Vec::with_capacity(MAX_PASSWORD_BYTES)),
            focus: cx.focus_handle().tab_stop(true),
            marked: false,
        }
    }

    /// 清空前覆盖缓冲中的每个字节，取消和关闭不保留上次密码。
    pub(super) fn clear(&mut self) {
        self.bytes.as_mut_slice().zeroize();
        self.bytes.clear();
        self.marked = false;
    }

    /// 转移唯一分配给零化字符串；空输入表示继续使用已保存凭据。
    pub(super) fn take(&mut self) -> Option<Zeroizing<String>> {
        self.marked = false;
        if self.bytes.is_empty() {
            return None;
        }
        let bytes = std::mem::replace(&mut *self.bytes, Vec::with_capacity(MAX_PASSWORD_BYTES));
        match String::from_utf8(bytes) {
            Ok(text) => Some(Zeroizing::new(text)),
            Err(error) => {
                let mut bytes = error.into_bytes();
                bytes.zeroize();
                None
            }
        }
    }

    /// 粘贴按 UTF-8 字符逐个截断并过滤控制字符，避免额外明文字符串或超过预分配容量。
    fn paste(&mut self, text: &str) {
        self.marked = false;
        for ch in text.chars().filter(|ch| !ch.is_control()) {
            if self.bytes.len() + ch.len_utf8() > MAX_PASSWORD_BYTES {
                break;
            }
            let mut buffer = [0; 4];
            self.bytes
                .extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
            buffer.zeroize();
        }
    }

    /// 删除末尾完整 UTF-8 字符时先覆盖其字节，避免截断后残留明文。
    fn backspace(&mut self) {
        let Some(index) = std::str::from_utf8(&self.bytes)
            .ok()
            .and_then(|s| s.char_indices().last().map(|(i, _)| i))
        else {
            return;
        };
        self.bytes[index..].zeroize();
        self.bytes.truncate(index);
    }
}

impl Render for RdpPasswordInput {
    /// 掩码、占位符与焦点使用不同主题状态，IME 只在密码控件获得焦点时生效。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = std::str::from_utf8(&self.bytes).map_or(0, |s| s.chars().count());
        let label = if count == 0 {
            crate::locale::text("一次性密码", "One-time password").to_string()
        } else {
            "•".repeat(count)
        };
        let focus = self.focus.clone();
        let entity = cx.entity().clone();
        let painter = canvas(
            |_, _, _| (),
            move |bounds, (), window, app| {
                window.handle_input(&focus, ElementInputHandler::new(bounds, entity), app);
            },
        )
        .absolute()
        .inset_0();
        div()
            .id("rdp-password-input")
            .test_support()
            .role(gpui_kit::Role::PasswordInput)
            .aria_label(crate::locale::text("一次性密码", "One-time password"))
            .key_context("KerminalTextInput")
            .track_focus(&self.focus)
            .relative()
            .w_full()
            .min_w_0()
            .h(rems(2.0))
            .flex()
            .items_center()
            .px_2()
            .rounded_sm()
            .border_1()
            .border_color(if self.focus.is_focused(window) {
                cx.theme().ring
            } else {
                cx.theme().border
            })
            .text_color(if count == 0 {
                cx.theme().muted_foreground
            } else {
                cx.theme().foreground
            })
            .child(label)
            .child(painter)
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|input, _, window, cx| {
                    window.focus(&input.focus, cx);
                    cx.stop_propagation();
                }),
            )
            .on_key_down(cx.listener(|input, event: &KeyDownEvent, _, cx| {
                let key = event.keystroke.key.as_str();
                if key.eq_ignore_ascii_case("backspace") {
                    input.backspace();
                    cx.notify();
                    cx.stop_propagation();
                } else if key.eq_ignore_ascii_case("escape") {
                    input.clear();
                    cx.notify();
                    cx.stop_propagation();
                } else if key.eq_ignore_ascii_case("enter") {
                    cx.emit(RdpPasswordSubmit);
                    cx.stop_propagation();
                } else if key.eq_ignore_ascii_case("v")
                    && (event.keystroke.modifiers.control || event.keystroke.modifiers.platform)
                {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        let text = Zeroizing::new(text);
                        input.paste(&text);
                        cx.notify();
                    }
                    cx.stop_propagation();
                }
            }))
    }
}

impl EntityInputHandler for RdpPasswordInput {
    /// 不向平台导出密码正文或缓存副本。
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }
    /// 输入始终追加在末尾；此处只报告位置，不报告秘密内容。
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = std::str::from_utf8(&self.bytes).map_or(0, |s| s.encode_utf16().count());
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }
    /// 组合中的密码不进入缓冲，只有最终提交可使用。
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.then_some(0..0)
    }
    /// 平台取消组合时不生成密码字符。
    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = false;
    }
    /// 只接受有界 UTF-8 文本，不触发超过预分配容量的隐式复制。
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = false;
        if self.bytes.len().saturating_add(text.len()) <= MAX_PASSWORD_BYTES
            && !text.chars().any(char::is_control)
        {
            self.bytes.extend_from_slice(text.as_bytes());
            cx.notify();
        }
    }
    /// 不缓存输入法候选，等待平台的最终提交。
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.marked = true;
    }
    /// 用控件边界作为输入法候选锚点，不暴露密码字符位置。
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }
    /// 此控件只支持末尾输入，不提供密码索引命中。
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
