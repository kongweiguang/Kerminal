//! RDP 画布的本地输入法边界。
//!
//! @author kongweiguang

use std::ops::Range;

use gpui_kit::{Bounds, Context, EntityInputHandler, Pixels, Point, UTF16Selection, Window};

use super::{RdpKeyboardEncoder, RdpSessionView, command};

impl EntityInputHandler for RdpSessionView {
    /// 远端桌面不暴露可查询的本地文本缓冲，避免把敏感桌面内容伪装为编辑器文本。
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }
    /// 平台 IME 需要一个稳定的空选择作为候选窗口锚点。
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }
    /// 只标记本地预编辑状态，不把未提交文字发送到远端。
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.ime_marked.then_some(0..0)
    }
    /// 取消预编辑只清空本地状态，不生成远端按键。
    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.ime_marked = false;
    }
    /// 仅已提交的文本进入远端 Unicode 输入流。
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let composed = std::mem::take(&mut self.ime_marked);
        let duplicate = self.skip_text.take().is_some_and(|(previous, at)| {
            !composed
                && at.elapsed() <= std::time::Duration::from_millis(150)
                && previous.as_str() == text
        });
        if self.is_connected() && !duplicate {
            for encoded in RdpKeyboardEncoder::encode_ime_text(text) {
                self.send_input(command(encoded), cx);
            }
        }
    }
    /// 组合中的文字留在平台 IME，避免远端收到每次候选更新。
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.skip_text = None;
        self.ime_marked = true;
    }
    /// 远端光标位置不可从本地文字推导，使用画布作为候选窗口锚点。
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }
    /// 远端内容没有本地文字索引，不能根据鼠标猜测。
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
