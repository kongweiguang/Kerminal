//! 原始 RDP 剪贴板文件描述符的安全边界测试。
//!
//! @author kongweiguang

use std::borrow::Cow;

use ironrdp_cliprdr::pdu::{ClipboardPdu, FileDescriptor, FormatDataResponse, PackedFileList};
use ironrdp_core::{Decode, ReadCursor};
use ironrdp_pdu::{
    mcs::{SendDataIndication, decode_send_data_indication},
    rdp::vc::{ChannelControlFlags, ChannelPduHeader},
    x224::X224,
};
use kerminal_infrastructure::connections::rdp_embedded::{
    cliprdr_raw::validate_file_list_pdu,
    cliprdr_raw_frames::{RawClipboardGate, RawFrameDecision},
};

/// 使用真实 IronRDP 编码器构造消息，再改写固定宽度的原始名称字段。
fn raw_name(name: &str) -> Vec<u8> {
    let list = PackedFileList {
        files: vec![FileDescriptor::new("safe.txt")],
    };
    let response = FormatDataResponse::new_file_list(&list).expect("file list");
    let mut pdu =
        ironrdp_core::encode_vec(&ClipboardPdu::FormatDataResponse(response)).expect("PDU");
    let name_field = &mut pdu[8 + 4 + 72..8 + 4 + 72 + 520];
    name_field.fill(0);
    for (index, unit) in name.encode_utf16().enumerate() {
        name_field[index * 2..index * 2 + 2].copy_from_slice(&unit.to_le_bytes());
    }
    pdu
}

/// 检验恶意原始路径及 NUL 后隐藏内容，避免依赖上游清洗后的名称。
#[test]
fn rdp_raw_file_list_rejects_traversal_devices_and_embedded_nul() {
    for name in [
        "../evil.txt",
        "C:\\evil.txt",
        "\\abs.txt",
        "CON.txt",
        "safe\0hidden.txt",
        "folder\\..\\evil",
    ] {
        assert!(
            validate_file_list_pdu(&raw_name(name)).is_err(),
            "accepted {name:?}"
        );
    }
    assert!(validate_file_list_pdu(&raw_name("中文\\safe.txt")).is_ok());
}

/// 声明数量、PDU 长度和数据截断必须一致，防止解析时先分配超量内存。
#[test]
fn rdp_raw_file_list_rejects_bad_count_and_truncation() {
    let mut pdu = raw_name("safe.txt");
    pdu[8..12].copy_from_slice(&2001u32.to_le_bytes());
    assert!(validate_file_list_pdu(&pdu).is_err());
    let pdu = raw_name("safe.txt");
    assert!(validate_file_list_pdu(&pdu[..pdu.len() - 1]).is_err());
    let mut oversized = raw_name("large.bin");
    let flags = u32::from_le_bytes(oversized[12..16].try_into().expect("flags")) | 0x40;
    oversized[12..16].copy_from_slice(&flags.to_le_bytes());
    oversized[12 + 68..12 + 72].copy_from_slice(&(512u32 * 1024 * 1024 + 1).to_le_bytes());
    assert!(validate_file_list_pdu(&oversized).is_err());
}

/// 使用真实 MCS 和 SVC 头构造分片，验证拒绝发生在上游解码之前。
fn frame(bytes: &[u8], length: usize, flags: ChannelControlFlags) -> Vec<u8> {
    let header = ChannelPduHeader {
        length: length as u32,
        flags,
    };
    let mut data = ironrdp_core::encode_vec(&header).expect("SVC header");
    data.extend_from_slice(bytes);
    ironrdp_core::encode_vec(&X224(SendDataIndication {
        initiator_id: 1001,
        channel_id: 1005,
        user_data: Cow::Owned(data),
    }))
    .expect("MCS frame")
}

/// 恶意文件列表的所有分片都被扣留，最终只交付协议失败而非清洗后的路径。
#[test]
fn rdp_raw_file_list_gate_rejects_before_ironrdp_sanitizes() {
    for name in [
        "../evil.txt",
        "C:\\evil.txt",
        "\\abs.txt",
        "CON.txt",
        "safe\0hidden.txt",
    ] {
        let bytes = raw_name(name);
        let first = frame(&bytes[..10], bytes.len(), ChannelControlFlags::FLAG_FIRST);
        let last = frame(&bytes[10..], bytes.len(), ChannelControlFlags::FLAG_LAST);
        let mut gate = RawClipboardGate::default();
        assert!(matches!(
            gate.push(first, true).expect("first"),
            RawFrameDecision::Pending
        ));
        let RawFrameDecision::Forward { frames, rejected } = gate.push(last, true).expect("last")
        else {
            panic!("complete")
        };
        assert!(rejected, "accepted {name:?}");
        assert_eq!(frames.len(), 1);
        let indication = decode_send_data_indication(&frames[0]).expect("indication");
        let mut cursor = ReadCursor::new(indication.user_data);
        ChannelPduHeader::decode(&mut cursor).expect("header");
        let pdu = ClipboardPdu::decode(&mut cursor).expect("PDU");
        assert!(matches!(pdu, ClipboardPdu::FormatDataResponse(response) if response.is_error()));
    }
}

/// 首片早于文件请求登记时也必须被暂存，避免服务端预发分片绕过原始校验。
#[test]
fn rdp_raw_file_list_gate_checks_request_registered_mid_fragment() {
    let bytes = raw_name("C:\\evil.txt");
    let first = frame(&bytes[..10], bytes.len(), ChannelControlFlags::FLAG_FIRST);
    let last = frame(&bytes[10..], bytes.len(), ChannelControlFlags::FLAG_LAST);
    let mut gate = RawClipboardGate::default();
    assert!(matches!(
        gate.push(first, false).expect("first"),
        RawFrameDecision::Pending
    ));
    let RawFrameDecision::Forward { rejected, .. } = gate.push(last, true).expect("last") else {
        panic!("complete")
    };
    assert!(rejected);
}

/// 没有文件请求时正常文本响应仍按原样交给上游。
#[test]
fn rdp_raw_clipboard_gate_preserves_non_file_response() {
    let pdu = ironrdp_core::encode_vec(&ClipboardPdu::FormatDataResponse(
        FormatDataResponse::new_unicode_string("text"),
    ))
    .expect("PDU");
    let original = frame(
        &pdu,
        pdu.len(),
        ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
    );
    let mut gate = RawClipboardGate::default();
    let RawFrameDecision::Forward { frames, rejected } =
        gate.push(original.clone(), false).expect("frame")
    else {
        panic!("complete")
    };
    assert!(!rejected);
    assert_eq!(frames, vec![original]);
}

/// 安全文件列表完整校验后原样放行，分片顺序与内容不变。
#[test]
fn rdp_raw_file_list_gate_forwards_safe_fragments_in_order() {
    let bytes = raw_name("目录\\file.txt");
    let first = frame(&bytes[..10], bytes.len(), ChannelControlFlags::FLAG_FIRST);
    let last = frame(&bytes[10..], bytes.len(), ChannelControlFlags::FLAG_LAST);
    let mut gate = RawClipboardGate::default();
    assert!(matches!(
        gate.push(first.clone(), true).expect("first"),
        RawFrameDecision::Pending
    ));
    let RawFrameDecision::Forward { frames, rejected } =
        gate.push(last.clone(), true).expect("last")
    else {
        panic!("complete")
    };
    assert!(!rejected);
    assert_eq!(frames, vec![first, last]);
}

/// 超大声明无需分配同等缓冲；即使代次变化也持续丢弃余下分片并返回失败。
#[test]
fn rdp_raw_file_list_gate_discards_oversized_fragments_without_disconnect() {
    let length = 16 * 1024 * 1024 + 9;
    let first = frame(&[5, 0], length, ChannelControlFlags::FLAG_FIRST);
    let last = frame(&[], length, ChannelControlFlags::FLAG_LAST);
    let mut gate = RawClipboardGate::default();
    assert!(matches!(
        gate.push(first, true).expect("first"),
        RawFrameDecision::Pending
    ));
    assert!(gate.is_buffering());
    let RawFrameDecision::Forward { frames, rejected } = gate.push(last, false).expect("last")
    else {
        panic!("complete")
    };
    assert!(rejected);
    assert_eq!(frames.len(), 1);
    let indication = decode_send_data_indication(&frames[0]).expect("indication");
    let mut cursor = ReadCursor::new(indication.user_data);
    ChannelPduHeader::decode(&mut cursor).expect("header");
    assert!(
        matches!(ClipboardPdu::decode(&mut cursor).expect("PDU"), ClipboardPdu::FormatDataResponse(response) if response.is_error())
    );
    assert!(!gate.is_buffering());
}

/// 超大文件内容只产生同一 stream 的失败响应，不把大分片交给上游重组。
#[test]
fn rdp_raw_oversized_file_contents_returns_stream_failure() {
    let first = frame(
        &[9, 0, 1, 0],
        16 * 1024 * 1024 + 100,
        ChannelControlFlags::FLAG_FIRST,
    );
    let last = frame(&[], 16 * 1024 * 1024 + 100, ChannelControlFlags::FLAG_LAST);
    let mut gate = RawClipboardGate::default();
    assert!(matches!(
        gate.push_oversized_content(first, 42).expect("first"),
        RawFrameDecision::Pending
    ));
    let RawFrameDecision::Forward { frames, rejected } = gate.push(last, false).expect("last")
    else {
        panic!("complete")
    };
    assert!(rejected);
    let indication = decode_send_data_indication(&frames[0]).expect("indication");
    let mut cursor = ReadCursor::new(indication.user_data);
    ChannelPduHeader::decode(&mut cursor).expect("header");
    assert!(
        matches!(ClipboardPdu::decode(&mut cursor).expect("PDU"), ClipboardPdu::FileContentsResponse(response) if response.is_error() && response.stream_id() == 42)
    );
}
