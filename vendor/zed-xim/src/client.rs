mod attribute_builder;

pub use self::attribute_builder::AttributeBuilder;
use crate::AHashMap;
use xim_parser::{
    Attr, Attribute, AttributeName, CaretDirection, CaretStyle, CommitData, Extension, Feedback,
    ForwardEventFlag, PreeditDrawStatus, Request,
};

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

/// 解码 XIM 复合文本；不支持的编码只记录警告并返回 `None`，避免请求处理 panic。
fn decode_compound_text(context: &str, bytes: &[u8]) -> Option<String> {
    match xim_ctext::compound_text_to_utf8(bytes) {
        Ok(text) => Some(text),
        Err(err) => {
            log::warn!(
                "Failed to decode XIM {} compound text ({} bytes): {}",
                context,
                bytes.len(),
                err
            );
            None
        }
    }
}

/// 同步请求即使处理失败也尝试回复；双错误时记录回复失败并优先返回处理器错误。
fn finish_synchronous<C: ClientCore>(
    client: &mut C,
    input_method_id: u16,
    input_context_id: u16,
    synchronous: bool,
    handler_result: Result<(), ClientError>,
    context: &str,
) -> Result<(), ClientError> {
    if !synchronous {
        return handler_result;
    }

    let sync_result = client.send_req(Request::SyncReply {
        input_method_id,
        input_context_id,
    });
    match (handler_result, sync_result) {
        (Err(err), Err(sync_err)) => {
            log::warn!(
                "Failed to send XIM SyncReply for {} after handler error: {}",
                context,
                sync_err
            );
            Err(err)
        }
        (Err(err), _) => Err(err),
        (Ok(()), sync_result) => sync_result,
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum ClientError {
    ReadProtocol(xim_parser::ReadError),
    XimError(xim_parser::ErrorCode, String),
    UnsupportedTransport,
    InvalidReply,
    NoXimServer,
    #[cfg(feature = "std")]
    Other(alloc::boxed::Box<dyn std::error::Error + Send + Sync>),
}

impl From<xim_parser::ReadError> for ClientError {
    fn from(e: xim_parser::ReadError) -> Self {
        Self::ReadProtocol(e)
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::ReadProtocol(e) => write!(f, "Can't read xim message: {}", e),
            ClientError::XimError(code, detail) => {
                write!(f, "Server send error code: {:?}, detail: {}", code, detail)
            }
            ClientError::UnsupportedTransport => write!(f, "Server Transport is not supported"),
            ClientError::InvalidReply => write!(f, "Invalid reply from server"),
            ClientError::NoXimServer => write!(f, "Can't connect xim server"),
            #[cfg(feature = "std")]
            ClientError::Other(e) => write!(f, "Other error: {}", e),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ClientError {}

/// 分发 XIM 请求，解码失败时跳过对应文本回调，并保留同步提交的回复语义。
pub fn handle_request<C: ClientCore>(
    client: &mut C,
    handler: &mut impl ClientHandler<C>,
    req: Request,
) -> Result<(), ClientError> {
    if log::log_enabled!(log::Level::Trace) {
        log::trace!("<-: {:?}", req);
    } else {
        log::debug!("<-: {}", req.name());
    }

    match req {
        Request::ConnectReply {
            server_major_protocol_version: _,
            server_minor_protocol_version: _,
        } => handler.handle_connect(client),
        Request::OpenReply {
            input_method_id,
            im_attrs,
            ic_attrs,
        } => {
            log::debug!("im_attrs: {:#?}", im_attrs);
            log::debug!("ic_attrs: {:#?}", ic_attrs);
            client.set_attrs(im_attrs, ic_attrs);
            // Require for uim
            client.send_req(Request::EncodingNegotiation {
                encodings: vec!["COMPOUND_TEXT".into()],
                encoding_infos: vec![],
                input_method_id,
            })
        }
        Request::EncodingNegotiationReply {
            input_method_id,
            index: _,
            category: _,
        } => handler.handle_open(client, input_method_id),
        Request::QueryExtensionReply {
            input_method_id: _,
            extensions,
        } => handler.handle_query_extension(client, &extensions),
        Request::GetImValuesReply {
            input_method_id,
            im_attributes,
        } => handler.handle_get_im_values(
            client,
            input_method_id,
            im_attributes
                .into_iter()
                .filter_map(|attr| {
                    client
                        .im_attributes()
                        .iter()
                        .find(|(_, v)| **v == attr.id)
                        .map(|(n, _)| (*n, attr.value))
                })
                .collect(),
        ),
        Request::SetIcValuesReply {
            input_method_id,
            input_context_id,
        } => handler.handle_set_ic_values(client, input_method_id, input_context_id),
        Request::CreateIcReply {
            input_method_id,
            input_context_id,
        } => handler.handle_create_ic(client, input_method_id, input_context_id),
        Request::DestroyIcReply {
            input_method_id,
            input_context_id,
        } => handler.handle_destroy_ic(client, input_method_id, input_context_id),
        Request::SetEventMask {
            input_method_id,
            input_context_id,
            forward_event_mask,
            synchronous_event_mask,
        } => handler.handle_set_event_mask(
            client,
            input_method_id,
            input_context_id,
            forward_event_mask,
            synchronous_event_mask,
        ),
        Request::CloseReply { input_method_id } => handler.handle_close(client, input_method_id),
        Request::DisconnectReply {} => {
            handler.handle_disconnect();
            Ok(())
        }
        Request::ResetIcReply {
            input_method_id,
            input_context_id,
            preedit_string,
        } => {
            let preedit_string = match decode_compound_text("ResetIcReply", &preedit_string) {
                Some(text) => text,
                None => return Ok(()),
            };
            handler.handle_reset_ic(client, input_method_id, input_context_id, &preedit_string)
        }
        Request::Error { code, detail, .. } => Err(ClientError::XimError(code, detail)),
        Request::ForwardEvent {
            xev,
            input_method_id,
            input_context_id,
            flag,
            ..
        } => {
            let handler_result = handler.handle_forward_event(
                client,
                input_method_id,
                input_context_id,
                flag,
                client.deserialize_event(&xev),
            );
            finish_synchronous(
                client,
                input_method_id,
                input_context_id,
                flag.contains(ForwardEventFlag::SYNCHRONOUS),
                handler_result,
                "ForwardEvent",
            )
        }
        Request::Commit {
            input_method_id,
            input_context_id,
            data,
        } => match data {
            CommitData::Keysym {
                keysym: _,
                syncronous,
            } => {
                log::warn!("Keysym commit is not supported");
                finish_synchronous(
                    client,
                    input_method_id,
                    input_context_id,
                    syncronous,
                    Ok(()),
                    "Commit",
                )
            }
            CommitData::Chars {
                commited,
                syncronous,
            } => {
                let handler_result = match decode_compound_text("Commit", &commited) {
                    Some(text) => {
                        handler.handle_commit(client, input_method_id, input_context_id, &text)
                    }
                    None => Ok(()),
                };
                finish_synchronous(
                    client,
                    input_method_id,
                    input_context_id,
                    syncronous,
                    handler_result,
                    "Commit",
                )
            }
            CommitData::Both {
                keysym: _,
                commited,
                syncronous,
            } => {
                if !commited.is_empty() {
                    let handler_result = match decode_compound_text("Commit", &commited) {
                        Some(text) => {
                            handler.handle_commit(client, input_method_id, input_context_id, &text)
                        }
                        None => Ok(()),
                    };
                    finish_synchronous(
                        client,
                        input_method_id,
                        input_context_id,
                        syncronous,
                        handler_result,
                        "Commit",
                    )
                } else {
                    log::warn!("Both commit data without text is not supported");
                    finish_synchronous(
                        client,
                        input_method_id,
                        input_context_id,
                        syncronous,
                        Ok(()),
                        "Commit",
                    )
                }
            }
        },
        Request::Sync {
            input_method_id,
            input_context_id,
        } => client.send_req(Request::SyncReply {
            input_method_id,
            input_context_id,
        }),
        Request::SyncReply { .. } => {
            // Nothing to do
            Ok(())
        }
        Request::PreeditStart {
            input_method_id,
            input_context_id,
        } => handler.handle_preedit_start(client, input_method_id, input_context_id),
        Request::PreeditDone {
            input_method_id,
            input_context_id,
        } => handler.handle_preedit_done(client, input_method_id, input_context_id),
        Request::PreeditDraw {
            input_method_id,
            input_context_id,
            caret,
            chg_first,
            chg_length,
            preedit_string,
            status,
            feedbacks,
        } => {
            let preedit_string = match decode_compound_text("PreeditDraw", &preedit_string) {
                Some(text) => text,
                None => return Ok(()),
            };
            handler.handle_preedit_draw(
                client,
                input_method_id,
                input_context_id,
                caret,
                chg_first,
                chg_length,
                status,
                &preedit_string,
                feedbacks,
            )
        }
        Request::PreeditCaret {
            input_method_id,
            input_context_id,
            mut position,
            direction,
            style,
        } => {
            // Handle the request.
            handler.handle_preedit_caret(
                client,
                input_method_id,
                input_context_id,
                &mut position,
                direction,
                style,
            )?;

            // Send the reply.
            client.send_req(Request::PreeditCaretReply {
                input_method_id,
                input_context_id,
                position,
            })
        }
        _ => {
            log::warn!("Unknown request {:?}", req);
            Ok(())
        }
    }
}

pub trait ClientCore {
    type XEvent;

    fn set_attrs(&mut self, ic_attrs: Vec<Attr>, im_attrs: Vec<Attr>);
    fn ic_attributes(&self) -> &AHashMap<AttributeName, u16>;
    fn im_attributes(&self) -> &AHashMap<AttributeName, u16>;
    fn serialize_event(&self, xev: &Self::XEvent) -> xim_parser::XEvent;
    fn deserialize_event(&self, xev: &xim_parser::XEvent) -> Self::XEvent;
    fn send_req(&mut self, req: Request) -> Result<(), ClientError>;
}

pub trait Client {
    type XEvent;

    fn build_ic_attributes(&self) -> AttributeBuilder;
    fn build_im_attributes(&self) -> AttributeBuilder;

    fn disconnect(&mut self) -> Result<(), ClientError>;
    fn open(&mut self, locale: &str) -> Result<(), ClientError>;
    fn close(&mut self, input_method_id: u16) -> Result<(), ClientError>;
    fn quert_extension(
        &mut self,
        input_method_id: u16,
        extensions: &[&str],
    ) -> Result<(), ClientError>;
    fn get_im_values(
        &mut self,
        input_method_id: u16,
        names: &[AttributeName],
    ) -> Result<(), ClientError>;
    fn set_ic_values(
        &mut self,
        input_method_id: u16,
        input_context_id: u16,
        ic_attributes: Vec<Attribute>,
    ) -> Result<(), ClientError>;
    fn create_ic(
        &mut self,
        input_method_id: u16,
        ic_attributes: Vec<Attribute>,
    ) -> Result<(), ClientError>;
    fn destroy_ic(
        &mut self,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError>;
    fn forward_event(
        &mut self,
        input_method_id: u16,
        input_context_id: u16,
        flag: ForwardEventFlag,
        xev: &Self::XEvent,
    ) -> Result<(), ClientError>;
    fn set_focus(&mut self, input_method_id: u16, input_context_id: u16)
        -> Result<(), ClientError>;
    fn unset_focus(
        &mut self,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError>;
    fn reset_ic(&mut self, input_method_id: u16, input_context_id: u16) -> Result<(), ClientError>;
}

impl<C> Client for C
where
    C: ClientCore,
{
    type XEvent = C::XEvent;

    fn build_ic_attributes(&self) -> AttributeBuilder {
        AttributeBuilder::new(self.ic_attributes())
    }

    fn build_im_attributes(&self) -> AttributeBuilder {
        AttributeBuilder::new(self.im_attributes())
    }

    fn open(&mut self, locale: &str) -> Result<(), ClientError> {
        self.send_req(Request::Open {
            locale: locale.into(),
        })
    }

    fn quert_extension(
        &mut self,
        input_method_id: u16,
        extensions: &[&str],
    ) -> Result<(), ClientError> {
        self.send_req(Request::QueryExtension {
            input_method_id,
            extensions: extensions.iter().map(|&e| e.into()).collect(),
        })
    }

    fn get_im_values(
        &mut self,
        input_method_id: u16,
        names: &[AttributeName],
    ) -> Result<(), ClientError> {
        self.send_req(Request::GetImValues {
            input_method_id,
            im_attributes: names
                .iter()
                .filter_map(|name| self.im_attributes().get(name).copied())
                .collect(),
        })
    }

    fn set_ic_values(
        &mut self,
        input_method_id: u16,
        input_context_id: u16,
        ic_attributes: Vec<Attribute>,
    ) -> Result<(), ClientError> {
        self.send_req(Request::SetIcValues {
            input_method_id,
            input_context_id,
            ic_attributes,
        })
    }

    fn create_ic(
        &mut self,
        input_method_id: u16,
        ic_attributes: Vec<Attribute>,
    ) -> Result<(), ClientError> {
        self.send_req(Request::CreateIc {
            input_method_id,
            ic_attributes,
        })
    }

    fn forward_event(
        &mut self,
        input_method_id: u16,
        input_context_id: u16,
        flag: ForwardEventFlag,
        xev: &Self::XEvent,
    ) -> Result<(), ClientError> {
        let ev = self.serialize_event(xev);
        self.send_req(Request::ForwardEvent {
            input_method_id,
            input_context_id,
            flag,
            serial_number: ev.sequence,
            xev: ev,
        })
    }

    fn disconnect(&mut self) -> Result<(), ClientError> {
        self.send_req(Request::Disconnect {})
    }

    fn close(&mut self, input_method_id: u16) -> Result<(), ClientError> {
        self.send_req(Request::Close { input_method_id })
    }

    fn destroy_ic(
        &mut self,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.send_req(Request::DestroyIc {
            input_method_id,
            input_context_id,
        })
    }

    fn set_focus(
        &mut self,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.send_req(Request::SetIcFocus {
            input_method_id,
            input_context_id,
        })
    }
    fn unset_focus(
        &mut self,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.send_req(Request::UnsetIcFocus {
            input_method_id,
            input_context_id,
        })
    }
    fn reset_ic(&mut self, input_method_id: u16, input_context_id: u16) -> Result<(), ClientError> {
        self.send_req(Request::ResetIc {
            input_method_id,
            input_context_id,
        })
    }
}

#[allow(unused_variables)]
pub trait ClientHandler<C: Client> {
    fn handle_connect(&mut self, client: &mut C) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_disconnect(&mut self) {}
    fn handle_open(&mut self, client: &mut C, input_method_id: u16) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_close(&mut self, client: &mut C, input_method_id: u16) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_query_extension(
        &mut self,
        client: &mut C,
        extensions: &[Extension],
    ) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_get_im_values(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        attributes: AHashMap<AttributeName, Vec<u8>>,
    ) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_set_ic_values(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_create_ic(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_destroy_ic(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_commit(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
        text: &str,
    ) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_forward_event(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
        flag: ForwardEventFlag,
        xev: C::XEvent,
    ) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_set_event_mask(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
        forward_event_mask: u32,
        synchronous_event_mask: u32,
    ) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_preedit_start(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_preedit_draw(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
        caret: i32,
        chg_first: i32,
        chg_len: i32,
        status: PreeditDrawStatus,
        preedit_string: &str,
        feedbacks: Vec<Feedback>,
    ) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_preedit_caret(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
        position: &mut i32,
        direction: CaretDirection,
        style: CaretStyle,
    ) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_preedit_done(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        Ok(())
    }
    fn handle_reset_ic(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
        preedit_text: &str,
    ) -> Result<(), ClientError> {
        Ok(())
    }
}

#[cfg(all(test, feature = "client"))]
mod tests {
    use super::*;
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    const INPUT_METHOD_ID: u16 = 7;
    const INPUT_CONTEXT_ID: u16 = 9;
    const GB2312_CTEXT: &[u8] = b"\x1b$(A\x30\x21";
    const INVALID_CTEXT: &[u8] = b"\x1b\xff";
    const INVALID_UTF8_CTEXT: &[u8] = b"\x1b%/1\x80\x88test";

    /// 返回当前解码器确实无法处理的样本；GB2312 在补丁版解码器中可能已受支持。
    fn undecodable_samples() -> Vec<&'static [u8]> {
        let mut samples = vec![INVALID_CTEXT, INVALID_UTF8_CTEXT];
        if xim_ctext::compound_text_to_utf8(GB2312_CTEXT).is_err() {
            samples.push(GB2312_CTEXT);
        }
        samples
    }

    /// 构造带固定编号的提交请求，缩短各语义测试的样板代码。
    fn commit_request(data: CommitData) -> Request {
        Request::Commit {
            input_method_id: INPUT_METHOD_ID,
            input_context_id: INPUT_CONTEXT_ID,
            data,
        }
    }

    /// 构造带固定编号的预编辑绘制请求。
    fn preedit_draw_request(preedit_string: &[u8]) -> Request {
        Request::PreeditDraw {
            input_method_id: INPUT_METHOD_ID,
            input_context_id: INPUT_CONTEXT_ID,
            caret: 0,
            chg_first: 0,
            chg_length: 0,
            preedit_string: preedit_string.to_vec(),
            status: PreeditDrawStatus::empty(),
            feedbacks: Vec::new(),
        }
    }

    /// 构造带固定编号的输入法重置回复请求。
    fn reset_ic_request(preedit_string: &[u8]) -> Request {
        Request::ResetIcReply {
            input_method_id: INPUT_METHOD_ID,
            input_context_id: INPUT_CONTEXT_ID,
            preedit_string: preedit_string.to_vec(),
        }
    }

    /// 构造用于验证同步转发回复的请求和固定 XEvent。
    fn forward_event_request(flag: ForwardEventFlag) -> Request {
        Request::ForwardEvent {
            input_method_id: INPUT_METHOD_ID,
            input_context_id: INPUT_CONTEXT_ID,
            flag,
            serial_number: 0,
            xev: xim_parser::XEvent {
                response_type: 0,
                detail: 0,
                sequence: 0,
                time: 0,
                root: 0,
                event: 0,
                child: 0,
                root_x: 0,
                root_y: 0,
                event_x: 0,
                event_y: 0,
                state: 0,
                same_screen: false,
            },
        }
    }

    /// 构造测试期望的同步回复请求。
    fn sync_reply_request() -> Request {
        Request::SyncReply {
            input_method_id: INPUT_METHOD_ID,
            input_context_id: INPUT_CONTEXT_ID,
        }
    }

    /// 断言测试期间只发送了预期的同步回复，或没有发送任何请求。
    fn assert_sync_reply(client: &MockClient, expected: bool) {
        if expected {
            assert_eq!(client.sent_requests, vec![sync_reply_request()]);
        } else {
            assert!(client.sent_requests.is_empty());
        }
    }

    /// 断言处理器返回的 InvalidReply，避免与 MockClient 的传输错误混淆。
    fn assert_invalid_reply(result: Result<(), ClientError>) {
        match result {
            Err(ClientError::InvalidReply) => {}
            _ => panic!("expected InvalidReply"),
        }
    }

    struct MockClient {
        sent_requests: Vec<Request>,
        fail_sync_reply: bool,
        ic_attributes: AHashMap<AttributeName, u16>,
        im_attributes: AHashMap<AttributeName, u16>,
    }

    impl MockClient {
        /// 创建不持有真实传输、仅记录出站请求的客户端。
        fn new() -> Self {
            Self {
                sent_requests: Vec::new(),
                fail_sync_reply: false,
                ic_attributes: AHashMap::default(),
                im_attributes: AHashMap::default(),
            }
        }
    }

    impl ClientCore for MockClient {
        type XEvent = xim_parser::XEvent;

        fn set_attrs(&mut self, _ic_attrs: Vec<Attr>, _im_attrs: Vec<Attr>) {}

        fn ic_attributes(&self) -> &AHashMap<AttributeName, u16> {
            &self.ic_attributes
        }

        fn im_attributes(&self) -> &AHashMap<AttributeName, u16> {
            &self.im_attributes
        }

        fn serialize_event(&self, xev: &Self::XEvent) -> xim_parser::XEvent {
            xev.clone()
        }

        fn deserialize_event(&self, xev: &xim_parser::XEvent) -> Self::XEvent {
            xev.clone()
        }

        fn send_req(&mut self, req: Request) -> Result<(), ClientError> {
            let is_sync_reply = match &req {
                Request::SyncReply { .. } => true,
                _ => false,
            };
            self.sent_requests.push(req);
            if self.fail_sync_reply && is_sync_reply {
                Err(ClientError::UnsupportedTransport)
            } else {
                Ok(())
            }
        }
    }

    #[derive(Default)]
    struct MockHandler {
        commits: Vec<String>,
        preedit_draws: Vec<String>,
        reset_ic_calls: Vec<String>,
        forward_event_calls: usize,
        fail_commit: bool,
        fail_forward_event: bool,
        fail_reset_ic: bool,
    }

    impl ClientHandler<MockClient> for MockHandler {
        fn handle_commit(
            &mut self,
            _client: &mut MockClient,
            _input_method_id: u16,
            _input_context_id: u16,
            text: &str,
        ) -> Result<(), ClientError> {
            self.commits.push(text.into());
            if self.fail_commit {
                Err(ClientError::InvalidReply)
            } else {
                Ok(())
            }
        }

        fn handle_forward_event(
            &mut self,
            _client: &mut MockClient,
            _input_method_id: u16,
            _input_context_id: u16,
            _flag: ForwardEventFlag,
            _xev: xim_parser::XEvent,
        ) -> Result<(), ClientError> {
            self.forward_event_calls += 1;
            if self.fail_forward_event {
                Err(ClientError::InvalidReply)
            } else {
                Ok(())
            }
        }

        fn handle_preedit_draw(
            &mut self,
            _client: &mut MockClient,
            _input_method_id: u16,
            _input_context_id: u16,
            _caret: i32,
            _chg_first: i32,
            _chg_len: i32,
            _status: PreeditDrawStatus,
            preedit_string: &str,
            _feedbacks: Vec<Feedback>,
        ) -> Result<(), ClientError> {
            self.preedit_draws.push(preedit_string.into());
            Ok(())
        }

        fn handle_reset_ic(
            &mut self,
            _client: &mut MockClient,
            _input_method_id: u16,
            _input_context_id: u16,
            preedit_text: &str,
        ) -> Result<(), ClientError> {
            self.reset_ic_calls.push(preedit_text.into());
            if self.fail_reset_ic {
                Err(ClientError::InvalidReply)
            } else {
                Ok(())
            }
        }
    }

    /// 无法解码的预编辑文本必须被跳过，不能触发回调或 panic。
    #[test]
    fn preedit_draw_skips_undecodable_ctext() {
        for bytes in undecodable_samples() {
            let mut client = MockClient::new();
            let mut handler = MockHandler::default();

            let result = handle_request(&mut client, &mut handler, preedit_draw_request(bytes));

            assert!(result.is_ok());
            assert!(handler.preedit_draws.is_empty());
            assert_sync_reply(&client, false);
        }
    }

    /// 无法解码的重置预编辑文本必须被跳过，不能触发回调或 panic。
    #[test]
    fn reset_ic_reply_skips_undecodable_ctext() {
        for bytes in undecodable_samples() {
            let mut client = MockClient::new();
            let mut handler = MockHandler::default();

            let result = handle_request(&mut client, &mut handler, reset_ic_request(bytes));

            assert!(result.is_ok());
            assert!(handler.reset_ic_calls.is_empty());
            assert_sync_reply(&client, false);
        }
    }

    /// 同步字符提交解码失败时仍须回复，但不得调用提交回调。
    #[test]
    fn synchronous_commit_skips_decode_error_and_sends_sync_reply() {
        for bytes in undecodable_samples() {
            let mut client = MockClient::new();
            let mut handler = MockHandler::default();

            let result = handle_request(
                &mut client,
                &mut handler,
                commit_request(CommitData::Chars {
                    commited: bytes.to_vec(),
                    syncronous: true,
                }),
            );

            assert!(result.is_ok());
            assert!(handler.commits.is_empty());
            assert_sync_reply(&client, true);
        }
    }

    /// 非同步字符提交解码失败时只跳过回调，不产生同步回复。
    #[test]
    fn asynchronous_commit_skips_decode_error_without_sync_reply() {
        for bytes in undecodable_samples() {
            let mut client = MockClient::new();
            let mut handler = MockHandler::default();

            let result = handle_request(
                &mut client,
                &mut handler,
                commit_request(CommitData::Chars {
                    commited: bytes.to_vec(),
                    syncronous: false,
                }),
            );

            assert!(result.is_ok());
            assert!(handler.commits.is_empty());
            assert_sync_reply(&client, false);
        }
    }

    /// 提交回调失败不能阻止同步回复，且原始回调错误仍需返回给调用方。
    #[test]
    fn synchronous_commit_sends_sync_reply_when_handler_fails() {
        let mut client = MockClient::new();
        let mut handler = MockHandler {
            fail_commit: true,
            ..MockHandler::default()
        };
        let text = "valid UTF-8";

        let result = handle_request(
            &mut client,
            &mut handler,
            commit_request(CommitData::Chars {
                commited: xim_ctext::utf8_to_compound_text(text),
                syncronous: true,
            }),
        );

        match result {
            Err(ClientError::InvalidReply) => {}
            _ => panic!("expected the commit handler error"),
        }
        assert_eq!(handler.commits, vec![String::from(text)]);
        assert_sync_reply(&client, true);
    }

    /// Keysym 仍不支持文本回调，但必须遵守同步回复开关。
    #[test]
    fn keysym_commit_preserves_sync_reply_semantics() {
        for &syncronous in &[false, true] {
            let mut client = MockClient::new();
            let mut handler = MockHandler::default();

            let result = handle_request(
                &mut client,
                &mut handler,
                commit_request(CommitData::Keysym {
                    keysym: 1,
                    syncronous,
                }),
            );

            assert!(result.is_ok());
            assert!(handler.commits.is_empty());
            assert_sync_reply(&client, syncronous);
        }
    }

    /// ResetIcReply 必须把处理器错误返回给调用方。
    #[test]
    fn reset_ic_reply_propagates_handler_error() {
        let mut client = MockClient::new();
        let mut handler = MockHandler {
            fail_reset_ic: true,
            ..MockHandler::default()
        };
        let text = "reset";
        let encoded = xim_ctext::utf8_to_compound_text(text);

        let result = handle_request(&mut client, &mut handler, reset_ic_request(&encoded));

        assert_invalid_reply(result);
        assert_eq!(handler.reset_ic_calls, vec![String::from(text)]);
        assert_sync_reply(&client, false);
    }

    /// 同步 ForwardEvent 在处理器失败后仍必须尝试 SyncReply。
    #[test]
    fn synchronous_forward_event_replies_after_handler_error() {
        let mut client = MockClient::new();
        let mut handler = MockHandler {
            fail_forward_event: true,
            ..MockHandler::default()
        };

        let result = handle_request(
            &mut client,
            &mut handler,
            forward_event_request(ForwardEventFlag::SYNCHRONOUS),
        );

        assert_invalid_reply(result);
        assert_eq!(handler.forward_event_calls, 1);
        assert_sync_reply(&client, true);
    }

    /// 非同步 ForwardEvent 不发送 SyncReply，并保留处理器错误。
    #[test]
    fn non_synchronous_forward_event_does_not_reply() {
        let mut client = MockClient::new();
        let mut handler = MockHandler {
            fail_forward_event: true,
            ..MockHandler::default()
        };

        let result = handle_request(
            &mut client,
            &mut handler,
            forward_event_request(ForwardEventFlag::empty()),
        );

        assert_invalid_reply(result);
        assert_eq!(handler.forward_event_calls, 1);
        assert_sync_reply(&client, false);
    }

    /// Both 的有效文本应进入提交回调，并分别尊重同步和非同步语义。
    #[test]
    fn both_commit_dispatches_valid_text_and_respects_synchronous() {
        for &syncronous in &[false, true] {
            let mut client = MockClient::new();
            let mut handler = MockHandler::default();
            let text = "both text";

            let result = handle_request(
                &mut client,
                &mut handler,
                commit_request(CommitData::Both {
                    keysym: 1,
                    commited: xim_ctext::utf8_to_compound_text(text),
                    syncronous,
                }),
            );

            assert!(result.is_ok());
            assert_eq!(handler.commits, vec![String::from(text)]);
            assert_sync_reply(&client, syncronous);
        }
    }

    /// Both 的不可解码文本应跳过回调，但同步时仍发送 SyncReply。
    #[test]
    fn both_commit_skips_undecodable_text_and_replies() {
        for bytes in undecodable_samples() {
            let mut client = MockClient::new();
            let mut handler = MockHandler::default();

            let result = handle_request(
                &mut client,
                &mut handler,
                commit_request(CommitData::Both {
                    keysym: 1,
                    commited: bytes.to_vec(),
                    syncronous: true,
                }),
            );

            assert!(result.is_ok());
            assert!(handler.commits.is_empty());
            assert_sync_reply(&client, true);
        }
    }

    /// Both 的空文本应跳过回调，但同步时仍发送 SyncReply。
    #[test]
    fn both_commit_without_text_still_replies() {
        let mut client = MockClient::new();
        let mut handler = MockHandler::default();

        let result = handle_request(
            &mut client,
            &mut handler,
            commit_request(CommitData::Both {
                keysym: 1,
                commited: Vec::new(),
                syncronous: true,
            }),
        );

        assert!(result.is_ok());
        assert!(handler.commits.is_empty());
        assert_sync_reply(&client, true);
    }

    /// Both 的有效文本在处理器失败时仍必须发送 SyncReply。
    #[test]
    fn both_commit_handler_error_still_replies() {
        let mut client = MockClient::new();
        let mut handler = MockHandler {
            fail_commit: true,
            ..MockHandler::default()
        };
        let text = "both failure";

        let result = handle_request(
            &mut client,
            &mut handler,
            commit_request(CommitData::Both {
                keysym: 1,
                commited: xim_ctext::utf8_to_compound_text(text),
                syncronous: true,
            }),
        );

        assert_invalid_reply(result);
        assert_eq!(handler.commits, vec![String::from(text)]);
        assert_sync_reply(&client, true);
    }

    /// 处理器与 SyncReply 同时失败时，必须保留处理器错误。
    #[test]
    fn double_error_preserves_handler_error() {
        let mut client = MockClient {
            fail_sync_reply: true,
            ..MockClient::new()
        };
        let mut handler = MockHandler {
            fail_commit: true,
            ..MockHandler::default()
        };
        let text = "double failure";

        let result = handle_request(
            &mut client,
            &mut handler,
            commit_request(CommitData::Chars {
                commited: xim_ctext::utf8_to_compound_text(text),
                syncronous: true,
            }),
        );

        assert_invalid_reply(result);
        assert_eq!(handler.commits, vec![String::from(text)]);
        assert_sync_reply(&client, true);
    }

    /// 合法 UTF-8 复合文本仍按原文传递给三类处理器。
    #[test]
    fn valid_ctext_reaches_handlers_unchanged() {
        let mut client = MockClient::new();
        let mut handler = MockHandler::default();
        let text = "Hello, XIM!";
        let encoded = xim_ctext::utf8_to_compound_text(text);

        let preedit_result =
            handle_request(&mut client, &mut handler, preedit_draw_request(&encoded));
        let commit_result = handle_request(
            &mut client,
            &mut handler,
            commit_request(CommitData::Chars {
                commited: encoded.clone(),
                syncronous: false,
            }),
        );
        let reset_result = handle_request(&mut client, &mut handler, reset_ic_request(&encoded));

        assert!(preedit_result.is_ok());
        assert!(commit_result.is_ok());
        assert!(reset_result.is_ok());
        assert_eq!(handler.preedit_draws, vec![String::from(text)]);
        assert_eq!(handler.commits, vec![String::from(text)]);
        assert_eq!(handler.reset_ic_calls, vec![String::from(text)]);
        assert_sync_reply(&client, false);
    }
}
