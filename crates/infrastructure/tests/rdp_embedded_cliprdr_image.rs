//! RDP 图片剪贴板格式协商与回声抑制测试。
//!
//! @author kongweiguang

use std::sync::Arc;

use image::{Rgba, RgbaImage};
use ironrdp_cliprdr::{
    backend::CliprdrBackend,
    pdu::{
        ClipboardFormat, ClipboardFormatId, ClipboardFormatName, FormatDataRequest,
        FormatDataResponse,
    },
};
use kerminal_infrastructure::{
    connections::rdp_embedded::{
        cliprdr::{ClipboardAction, TextClipboardBackend},
        cliprdr_image::ClipboardImage,
    },
    platform::rdp_clipboard::image::{decode_png, dib_to_png, encode_png},
};

/// 使用包含透明像素的小图，确保对协议格式的验证不会依赖系统剪贴板。
fn sample() -> ClipboardImage {
    let mut image = RgbaImage::new(2, 1);
    image.put_pixel(0, 0, Rgba([12, 34, 56, 78]));
    image.put_pixel(1, 0, Rgba([200, 100, 50, 255]));
    ClipboardImage::from_png(Arc::from(encode_png(image).expect("encode"))).expect("prepare")
}

/// 本地图片以 PNG 和 DIB 同时通告，远端按各自 ID 请求时获得正确内容。
#[test]
fn rdp_cliprdr_image_local_formats_and_responses() {
    let mut backend = TextClipboardBackend::default();
    let image = sample();
    assert!(backend.set_local_image(image.clone()));
    let formats = backend.local_formats();
    assert_eq!(formats.len(), 2);
    assert_eq!(formats[0].name().expect("name").value(), "PNG");
    assert_eq!(formats[1].id(), ClipboardFormatId::CF_DIB);
    backend.on_format_data_request(FormatDataRequest {
        format: formats[0].id(),
    });
    backend.on_format_data_request(FormatDataRequest {
        format: ClipboardFormatId::CF_DIB,
    });
    let actions = backend.take_actions().expect("actions");
    let [
        ClipboardAction::SendText(png),
        ClipboardAction::SendText(dib),
    ] = actions.as_slice()
    else {
        panic!("image responses")
    };
    assert_eq!(png.data(), &*image.png);
    assert_eq!(
        decode_png(&dib_to_png(dib.data()).expect("DIB")).expect("decoded"),
        decode_png(&image.png).expect("original")
    );
}

/// PNG 与 DIB 重编码后像素相同仍应抑制回声，过期响应不能覆盖新复制。
#[test]
fn rdp_cliprdr_image_remote_echo_and_generation() {
    let mut backend = TextClipboardBackend::default();
    let local = sample();
    assert!(backend.set_local_image(local.clone()));
    let png_format = ClipboardFormatId::new(0xc100);
    backend.on_remote_copy(&[
        ClipboardFormat::new(png_format).with_name(ClipboardFormatName::new_static("PNG")),
        ClipboardFormat::new(ClipboardFormatId::CF_DIB),
    ]);
    let actions = backend.take_actions().expect("actions");
    let [ClipboardAction::RequestImage { generation, format }] = actions.as_slice() else {
        panic!("request")
    };
    assert_eq!(*format, png_format);
    assert!(
        backend
            .mark_image_requested(*generation, *format)
            .expect("register")
    );
    backend.on_format_data_response(FormatDataResponse::new_data(local.png.to_vec()));
    let actions = backend.take_actions().expect("response");
    let [
        ClipboardAction::DecodeImage {
            generation, bytes, ..
        },
    ] = actions.as_slice()
    else {
        panic!("decode")
    };
    let echoed = ClipboardImage::from_png(Arc::from(bytes.clone())).expect("decode PNG");
    assert!(!backend.accept_remote_image(*generation, &echoed));
    let via_dib = ClipboardImage::from_dib(&local.dib).expect("decode DIB");
    assert_eq!(local.hash, via_dib.hash);
    backend.set_local_text("newer".to_owned()).expect("text");
    assert!(!backend.accept_remote_image(*generation, &via_dib));
}

/// 远端先复制文本再复制旧图片时，旧的本地摘要不能吞掉新剪贴板事件。
#[test]
fn rdp_cliprdr_image_after_remote_text_is_not_an_echo() {
    let mut backend = TextClipboardBackend::default();
    let image = sample();
    assert!(backend.set_local_image(image.clone()));
    backend.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]);
    let actions = backend.take_actions().expect("text request");
    let [ClipboardAction::RequestText { generation }] = actions.as_slice() else {
        panic!("text request")
    };
    assert!(backend.mark_text_requested(*generation).expect("register"));
    backend.on_format_data_response(FormatDataResponse::new_unicode_string("new remote text"));
    assert!(matches!(
        backend.take_actions().expect("text").as_slice(),
        [ClipboardAction::RemoteText(_)]
    ));
    backend.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_DIB)]);
    let actions = backend.take_actions().expect("image request");
    let [ClipboardAction::RequestImage { generation, format }] = actions.as_slice() else {
        panic!("image request")
    };
    assert!(
        backend
            .mark_image_requested(*generation, *format)
            .expect("register")
    );
    backend.on_format_data_response(FormatDataResponse::new_data(image.dib.to_vec()));
    let actions = backend.take_actions().expect("image response");
    let [
        ClipboardAction::DecodeImage {
            generation, bytes, ..
        },
    ] = actions.as_slice()
    else {
        panic!("image decode")
    };
    let received = ClipboardImage::from_dib(bytes).expect("decode DIB");
    assert!(backend.accept_remote_image(*generation, &received));
}

/// 同时提供文本和图片时，旧 UI 仍收到文本，图片事件也不会让文本回声重新通告。
#[test]
fn rdp_cliprdr_mixed_text_and_image_preserve_text_compatibility() {
    let mut backend = TextClipboardBackend::default();
    let image = sample();
    let png_format = ClipboardFormatId::new(0xc100);
    backend.on_remote_copy(&[
        ClipboardFormat::new(png_format).with_name(ClipboardFormatName::new_static("PNG")),
        ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
    ]);
    let actions = backend.take_actions().expect("requests");
    let [
        ClipboardAction::RequestText {
            generation: text_generation,
        },
        ClipboardAction::RequestImage {
            generation: image_generation,
            format,
        },
    ] = actions.as_slice()
    else {
        panic!("mixed requests")
    };
    assert_eq!(text_generation, image_generation);
    assert!(
        backend
            .mark_text_requested(*text_generation)
            .expect("text registered")
    );
    assert!(
        backend
            .mark_image_requested(*image_generation, *format)
            .expect("image registered")
    );
    backend.on_format_data_response(FormatDataResponse::new_unicode_string("remote text"));
    assert!(
        matches!(backend.take_actions().expect("text response").as_slice(), [ClipboardAction::RemoteText(text)] if text == "remote text")
    );
    backend.on_format_data_response(FormatDataResponse::new_data(image.png.to_vec()));
    let actions = backend.take_actions().expect("image response");
    let [
        ClipboardAction::DecodeImage {
            generation, bytes, ..
        },
    ] = actions.as_slice()
    else {
        panic!("decode image")
    };
    let received = ClipboardImage::from_png(Arc::from(bytes.clone())).expect("PNG");
    assert!(backend.accept_remote_image(*generation, &received));
    assert!(
        !backend
            .set_local_text("remote text".to_owned())
            .expect("text echo")
    );
}
