use std::default::Default;

use x11rb::protocol::{Event, xproto};
use xim::{AHashMap, AttributeName, Client, ClientError, ClientHandler, InputStyle};

pub enum XimCallbackEvent {
    XimXEvent(x11rb::protocol::Event),
    XimPreeditEvent(xproto::Window, String),
    XimPreeditDone(xproto::Window),
    XimCommitEvent(xproto::Window, String),
}

pub struct XimHandler {
    pub im_id: u16,
    pub ic_id: u16,
    pub connected: bool,
    pub window: xproto::Window,
    pub last_callback_event: Option<XimCallbackEvent>,
    preedit: String,
}

impl XimHandler {
    pub fn new() -> Self {
        Self {
            im_id: Default::default(),
            ic_id: Default::default(),
            connected: false,
            window: Default::default(),
            last_callback_event: None,
            preedit: String::new(),
        }
    }

    /// 清空增量预编辑缓冲，避免重置或断连后旧组合文本泄漏到新会话。
    pub fn clear_preedit(&mut self) {
        self.preedit.clear();
    }
}

/// 按 Unicode 标量字符而非 UTF-8 字节解释 XIM 的修改范围，并把负数及越界范围钳制到缓冲区内。
///
/// `chg_first` 是替换起点的字符索引，`chg_len` 是待替换的字符数；`NO_STRING` 时删除该范围，
/// 否则用新预编辑文本替换，从而支持增量更新。
fn apply_preedit_draw(
    buffer: &mut String,
    chg_first: i32,
    chg_len: i32,
    status: xim::PreeditDrawStatus,
    preedit_string: &str,
) {
    let char_count = buffer.chars().count();
    let start_char = (chg_first.max(0) as usize).min(char_count);
    let len_chars = (chg_len.max(0) as usize).min(char_count.saturating_sub(start_char));
    let end_char = start_char + len_chars;
    let start_byte = buffer
        .char_indices()
        .nth(start_char)
        .map_or(buffer.len(), |(byte_index, _)| byte_index);
    let end_byte = buffer
        .char_indices()
        .nth(end_char)
        .map_or(buffer.len(), |(byte_index, _)| byte_index);

    if status.contains(xim::PreeditDrawStatus::NO_STRING) {
        buffer.replace_range(start_byte..end_byte, "");
    } else {
        buffer.replace_range(start_byte..end_byte, preedit_string);
    }
}

impl<C: Client<XEvent = xproto::KeyPressEvent>> ClientHandler<C> for XimHandler {
    fn handle_connect(&mut self, client: &mut C) -> Result<(), ClientError> {
        client.open("C")
    }

    /// 断连时同时清除缓冲和连接状态，避免重连复用半截预编辑。
    fn handle_disconnect(&mut self) {
        self.preedit.clear();
        self.connected = false;
    }

    fn handle_open(&mut self, client: &mut C, input_method_id: u16) -> Result<(), ClientError> {
        self.im_id = input_method_id;

        client.get_im_values(input_method_id, &[AttributeName::QueryInputStyle])
    }

    fn handle_get_im_values(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        _attributes: AHashMap<AttributeName, Vec<u8>>,
    ) -> Result<(), ClientError> {
        let ic_attributes = client
            .build_ic_attributes()
            .push(AttributeName::InputStyle, InputStyle::PREEDIT_CALLBACKS)
            .push(AttributeName::ClientWindow, self.window)
            .push(AttributeName::FocusWindow, self.window)
            .build();
        client.create_ic(input_method_id, ic_attributes)
    }

    fn handle_create_ic(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.connected = true;
        self.ic_id = input_context_id;
        Ok(())
    }

    /// 提交文本后清空预编辑缓冲，防止后续增量绘制把已提交内容再次拼接。
    fn handle_commit(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        _input_context_id: u16,
        text: &str,
    ) -> Result<(), ClientError> {
        self.preedit.clear();
        self.last_callback_event = Some(XimCallbackEvent::XimCommitEvent(
            self.window,
            String::from(text),
        ));
        Ok(())
    }

    fn handle_forward_event(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        _input_context_id: u16,
        _flag: xim::ForwardEventFlag,
        xev: C::XEvent,
    ) -> Result<(), ClientError> {
        match xev.response_type {
            x11rb::protocol::xproto::KEY_PRESS_EVENT => {
                self.last_callback_event = Some(XimCallbackEvent::XimXEvent(Event::KeyPress(xev)));
            }
            x11rb::protocol::xproto::KEY_RELEASE_EVENT => {
                self.last_callback_event =
                    Some(XimCallbackEvent::XimXEvent(Event::KeyRelease(xev)));
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_close(&mut self, client: &mut C, _input_method_id: u16) -> Result<(), ClientError> {
        client.disconnect()
    }

    /// 新组合开始时丢弃上一个会话的缓冲，增量偏移只能作用于当前预编辑。
    fn handle_preedit_start(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        _input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.preedit.clear();
        Ok(())
    }

    /// 按 XIM 的字符偏移增量更新完整预编辑，再向窗口发送统一快照。
    fn handle_preedit_draw(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        _input_context_id: u16,
        _caret: i32,
        chg_first: i32,
        chg_len: i32,
        status: xim::PreeditDrawStatus,
        preedit_string: &str,
        _feedbacks: Vec<xim::Feedback>,
    ) -> Result<(), ClientError> {
        // XIMReverse: 1, XIMPrimary: 8, XIMTertiary: 32: selected text
        // XIMUnderline: 2, XIMSecondary: 16: underlined text
        // XIMHighlight: 4: normal text
        // XIMVisibleToForward: 64, XIMVisibleToBackward: 128, XIMVisibleCenter: 256: text align position
        // XIMPrimary, XIMHighlight, XIMSecondary, XIMTertiary are not specified,
        // but interchangeable as above
        // Currently there's no way to support these.
        apply_preedit_draw(
            &mut self.preedit,
            chg_first,
            chg_len,
            status,
            preedit_string,
        );
        self.last_callback_event = Some(XimCallbackEvent::XimPreeditEvent(
            self.window,
            self.preedit.clone(),
        ));
        Ok(())
    }

    /// 预编辑结束时清空缓冲，并通知客户端删除仍显示的标记文本。
    fn handle_preedit_done(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        _input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.preedit.clear();
        self.last_callback_event = Some(XimCallbackEvent::XimPreeditDone(self.window));
        Ok(())
    }

    /// 输入上下文重置后丢弃旧增量状态，避免后续绘制沿用失效的字符偏移。
    fn handle_reset_ic(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        _input_context_id: u16,
        _preedit_text: &str,
    ) -> Result<(), ClientError> {
        self.preedit.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::apply_preedit_draw;
    use xim::PreeditDrawStatus;

    /// 验证空缓冲和非空缓冲都能按字符范围完整替换。
    #[test]
    fn full_replace_handles_empty_and_non_empty_buffers() {
        let mut empty = String::new();
        apply_preedit_draw(&mut empty, 0, 0, PreeditDrawStatus::empty(), "你好");
        assert_eq!(empty, "你好");

        let mut buffer = String::from("旧文本");
        apply_preedit_draw(&mut buffer, 0, 3, PreeditDrawStatus::empty(), "新文本");
        assert_eq!(buffer, "新文本");
    }

    /// 验证在当前字符末尾以零长度范围增量追加文本。
    #[test]
    fn incremental_append_uses_char_offsets() {
        let mut buffer = String::from("你");
        apply_preedit_draw(&mut buffer, 1, 0, PreeditDrawStatus::empty(), "好");
        assert_eq!(buffer, "你好");

        apply_preedit_draw(&mut buffer, 2, 0, PreeditDrawStatus::empty(), "世界");
        assert_eq!(buffer, "你好世界");
    }

    /// 验证多字节字符的中间替换按字符数而非 UTF-8 字节数计算。
    #[test]
    fn middle_replace_handles_multibyte_characters() {
        let mut buffer = String::from("你好世界");
        apply_preedit_draw(&mut buffer, 1, 2, PreeditDrawStatus::empty(), "中文");
        assert_eq!(buffer, "你中文界");
    }

    /// 验证 NO_STRING 只删除指定范围，忽略携带的预编辑字符串。
    #[test]
    fn no_string_deletes_without_inserting_preedit() {
        let mut buffer = String::from("你好世界");
        apply_preedit_draw(&mut buffer, 1, 2, PreeditDrawStatus::NO_STRING, "不应插入");
        assert_eq!(buffer, "你界");
    }

    /// 验证负数和越界偏移均被钳制，不会造成越界 panic。
    #[test]
    fn negative_and_out_of_bounds_ranges_are_clamped() {
        let mut negative = String::from("你好");
        apply_preedit_draw(&mut negative, -7, -3, PreeditDrawStatus::empty(), "甲");
        assert_eq!(negative, "甲你好");

        let mut negative_start = String::from("你好");
        apply_preedit_draw(&mut negative_start, -7, 1, PreeditDrawStatus::empty(), "甲");
        assert_eq!(negative_start, "甲好");

        let mut excessive_len = String::from("你好");
        apply_preedit_draw(
            &mut excessive_len,
            1,
            i32::MAX,
            PreeditDrawStatus::empty(),
            "甲",
        );
        assert_eq!(excessive_len, "你甲");

        let mut past_end = String::from("你好");
        apply_preedit_draw(
            &mut past_end,
            i32::MAX,
            i32::MAX,
            PreeditDrawStatus::empty(),
            "甲",
        );
        assert_eq!(past_end, "你好甲");
    }
}
