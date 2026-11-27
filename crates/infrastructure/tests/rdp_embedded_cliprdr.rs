//! RDP 文本剪贴板的大小、协议编码与回声边界。
//!
//! @author kongweiguang

use ironrdp_cliprdr::{
    backend::CliprdrBackend,
    pdu::{ClipboardFormat, ClipboardFormatId, FormatDataRequest, FormatDataResponse},
};
use kerminal_infrastructure::connections::rdp_embedded::cliprdr::{
    ClipboardAction, MAX_CLIPBOARD_BYTES, TextClipboardBackend,
};
use kerminal_infrastructure::connections::rdp_embedded::cliprdr_limit::ClipboardPduLimit;

/// 将一次远端 Unicode 格式变更转为已登记的请求代次。
fn request_remote(backend: &mut TextClipboardBackend) -> u64 {
    backend.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]);
    let actions = backend.take_actions().expect("actions");
    let [ClipboardAction::RequestText { generation }] = actions.as_slice() else {
        panic!("expected Unicode request")
    };
    assert!(backend.mark_text_requested(*generation).expect("request"));
    *generation
}

/// 文本线数据包含 UTF-16 终止符，大小不能只按 UTF-8 计算。
#[test]
fn rdp_cliprdr_enforces_size_and_unicode_format() {
    let mut backend = TextClipboardBackend::default();
    let fits = "a".repeat(MAX_CLIPBOARD_BYTES / 2 - 1);
    assert!(
        backend
            .set_local_text(fits)
            .expect("maximum")
            .then_some(())
            .is_some()
    );
    assert!(
        backend
            .set_local_text("a".repeat(MAX_CLIPBOARD_BYTES / 2))
            .is_err()
    );
    assert!(backend.set_local_text("text\0suffix".to_owned()).is_err());
    assert!(
        backend
            .set_local_text("😀".repeat(MAX_CLIPBOARD_BYTES / 4))
            .is_err()
    );
    assert!(
        backend
            .set_local_text("中文".to_owned())
            .expect("Chinese text")
    );
    backend.on_format_data_request(FormatDataRequest {
        format: ClipboardFormatId::CF_UNICODETEXT,
    });
    let actions = backend.take_actions().expect("response");
    let [ClipboardAction::SendText(response)] = actions.as_slice() else {
        panic!("expected response")
    };
    assert_eq!(response.to_unicode_string().expect("UTF-16"), "中文");
}

/// 本地到远端再回来的内容不重复投递；远端内容被本地回写时不再次广播。
#[test]
fn rdp_cliprdr_suppresses_bidirectional_echo_and_stale_results() {
    let mut backend = TextClipboardBackend::default();
    assert!(backend.set_local_text("local".to_owned()).expect("local"));
    request_remote(&mut backend);
    backend.on_format_data_response(FormatDataResponse::new_unicode_string("local"));
    assert!(backend.take_actions().expect("echo").is_empty());
    request_remote(&mut backend);
    backend.on_format_data_response(FormatDataResponse::new_unicode_string("远端"));
    let actions = backend.take_actions().expect("remote");
    assert!(matches!(actions.as_slice(), [ClipboardAction::RemoteText(text)] if text == "远端"));
    assert!(
        !backend
            .set_local_text("远端".to_owned())
            .expect("remote echo")
    );
    assert!(
        backend
            .set_local_text("new local".to_owned())
            .expect("new local")
    );
    request_remote(&mut backend);
    backend.on_format_data_response(FormatDataResponse::new_unicode_string("远端"));
    assert!(
        matches!(backend.take_actions().expect("remote again").as_slice(), [ClipboardAction::RemoteText(text)] if text == "远端")
    );
    request_remote(&mut backend);
    assert!(
        backend
            .set_local_text("local wins".to_owned())
            .expect("new local text")
    );
    backend.on_format_data_response(FormatDataResponse::new_unicode_string("outdated"));
    assert!(backend.take_actions().expect("stale remote").is_empty());
    request_remote(&mut backend);
    request_remote(&mut backend);
    backend.on_format_data_response(FormatDataResponse::new_unicode_string("stale"));
    assert!(backend.take_actions().expect("stale").is_empty());
    backend.on_format_data_response(FormatDataResponse::new_unicode_string("new"));
    assert!(
        matches!(backend.take_actions().expect("new").as_slice(), [ClipboardAction::RemoteText(text)] if text == "new")
    );
}

/// 通道声明和压缩分片总量都在上游重组前受限，防止超大数据先耗尽内存。
#[test]
fn rdp_cliprdr_limits_fragments_before_reassembly() {
    use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
    use kerminal_infrastructure::platform::rdp_clipboard::image::MAX_IMAGE_BYTES;
    let mut guard = ClipboardPduLimit::default();
    let oversized = ChannelPduHeader {
        length: u32::try_from(MAX_IMAGE_BYTES + 9).expect("length"),
        flags: ChannelControlFlags::FLAG_FIRST,
    };
    assert!(
        guard
            .inspect(&ironrdp_core::encode_vec(&oversized).expect("header"))
            .is_err()
    );
    let first = ChannelPduHeader {
        length: 1,
        flags: ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::PACKET_COMPRESSED,
    };
    let mut fragment = ironrdp_core::encode_vec(&first).expect("first header");
    fragment.extend(vec![0; MAX_IMAGE_BYTES]);
    guard.inspect(&fragment).expect("first fragment");
    let next = ChannelPduHeader {
        length: 1,
        flags: ChannelControlFlags::PACKET_COMPRESSED,
    };
    let mut fragment = ironrdp_core::encode_vec(&next).expect("next header");
    fragment.extend([0; 9]);
    assert!(guard.inspect(&fragment).is_err());
}

/// 超大、未终止和无效 UTF-16 输入必须拒绝，不能生成截断的剪贴板事件。
#[test]
fn rdp_cliprdr_rejects_oversize_and_invalid_remote_payload() {
    let mut backend = TextClipboardBackend::default();
    for bytes in [
        vec![0; MAX_CLIPBOARD_BYTES + 2],
        vec![65, 0],
        vec![0x00, 0xd8, 0, 0],
    ] {
        request_remote(&mut backend);
        backend.on_format_data_response(FormatDataResponse::new_data(bytes));
        assert!(matches!(
            backend.take_actions().expect("actions").as_slice(),
            [ClipboardAction::Failed(_)]
        ));
    }
}
