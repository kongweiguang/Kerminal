//! Testing the security boundaries of the original RDP clipboard file descriptor.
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

/// Construct messages using the actual IronRDP encoder, and then reformat the original name field to a fixed width format.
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

/// Check for malicious original paths and any hidden contents caused by NUL characters. Avoid relying on names that have been cleaned by the upstream system.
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

/// The number of declarations, the length of PDUs, and data truncation must all be consistent. This helps prevent excessive memory allocation during parsing.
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

/// Construct fragments using actual MCS and SVC headers. Verify that rejection occurs before upstream decoding.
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

/// All fragments of the malicious file list were retained. As a result, only the failed parts of the agreement were delivered, not the cleaned-up version of the file.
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

/// The first piece of data must also be stored in a temporary storage mechanism, just like when the file is requested for registration. This ensures that the server does not prematurely distribute the fragments, thereby avoiding any potential issues related to original verification processes.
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

/// When there are no file requests, the normal text response is still transmitted to the upstream party as it was originally.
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

/// After complete verification of the security file list, it is allowed to proceed as is. The order and content of the files remain unchanged.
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

/// No equal buffer allocation is required for ultra-large statements; even if the generation changes, the remaining fragments will continue to be discarded and the operation will fail.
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

/// For extremely large files, only failure responses related to the same stream are generated. Large fragments are not sent to the upstream server for reassembly.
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
