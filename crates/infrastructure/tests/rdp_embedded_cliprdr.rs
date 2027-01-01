//! The size of the RDP text clipboard, protocol encoding, and echo boundaries.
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

/// Convert a single remote Unicode format change into a registered request generation.
fn request_remote(backend: &mut TextClipboardBackend) -> u64 {
    backend.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]);
    let actions = backend.take_actions().expect("actions");
    let [ClipboardAction::RequestText { generation }] = actions.as_slice() else {
        panic!("expected Unicode request")
    };
    assert!(backend.mark_text_requested(*generation).expect("request"));
    *generation
}

/// Text line data includes UTF-16 terminators, so its size cannot be calculated based solely on UTF-8 standards.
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

/// Content that is sent from the local system to the remote server and then back again will not be delivered again; similarly, when content from the remote server is written back to the local system, it will not be broadcast again.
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

/// Both the channel declaration and the total amount of compressed slices are limited before upstream recombination, to prevent excessive data from consuming all memory.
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

/// Super-large, unfinished, or invalid UTF-16 inputs must be rejected. No clipboard events with truncated content can be generated.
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
