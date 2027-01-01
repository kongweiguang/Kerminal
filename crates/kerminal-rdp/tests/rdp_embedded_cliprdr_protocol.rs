//! Use the real CliprdrClient and session file scheduling verification protocol.
//!
//! @author kongweiguang

#[macro_use]
#[path = "rdp_embedded_cliprdr_support.rs"]
mod support;
rdp_cliprdr_harness!();

/// The local directory is registered using a list of actual formats, and then processed based on indexes for determining the SIZE and RANGE values with offsets.
#[cfg(windows)]
#[tokio::test]
async fn rdp_cliprdr_protocol_local_files_size_and_range() {
    let temp = tempfile::tempdir().expect("temp");
    let folder = temp.path().join("资料");
    fs::create_dir_all(folder.join("nested")).expect("directory");
    fs::write(folder.join("nested").join("data.txt"), b"abcdef").expect("file");
    let (mut stage, mut manager, events, mut metadata, close) =
        setup(temp.path().join("cache")).await;
    manager
        .begin_local(&mut stage, vec![folder], None)
        .expect("scan");
    let _advertisement = next_frame(&mut stage, &mut manager, &events).await;
    let messages = receive(
        &mut stage,
        ClipboardPdu::FormatDataRequest(FormatDataRequest {
            format: ClipboardFormatId::new(0xc0fe),
        }),
    );
    assert_eq!(messages.len(), 1);
    let data = messages[0].encode_unframed_pdu().expect("format response");
    let ClipboardPdu::FormatDataResponse(response) =
        decode::<ClipboardPdu<'_>>(&data).expect("PDU")
    else {
        panic!("file list")
    };
    let list = response.to_file_list().expect("packed list");
    assert_eq!(list.files.len(), 3);
    assert_eq!(list.files[2].name, "资料\\nested\\data.txt");
    for (stream_id, flags, position, requested_size, expected) in [
        (
            11,
            FileContentsFlags::SIZE,
            0,
            8,
            6u64.to_le_bytes().to_vec(),
        ),
        (12, FileContentsFlags::RANGE, 2, 3, b"cde".to_vec()),
    ] {
        let request = FileContentsRequest {
            stream_id,
            index: 2,
            flags,
            position,
            requested_size,
            data_id: None,
        };
        assert!(receive(&mut stage, ClipboardPdu::FileContentsRequest(request)).is_empty());
        worker_clipboard::drain(
            &mut stage,
            &mut metadata,
            &events,
            RdpSessionPhase::Connected,
            &mut manager,
        )
        .await
        .expect("queue read");
        let response = file_response(&next_frame(&mut stage, &mut manager, &events).await);
        assert_eq!(response, (stream_id, expected, false));
    }
    let duplicate = FileContentsRequest {
        stream_id: 15,
        index: 2,
        flags: FileContentsFlags::SIZE,
        position: 0,
        requested_size: 8,
        data_id: None,
    };
    receive(
        &mut stage,
        ClipboardPdu::FileContentsRequest(duplicate.clone()),
    );
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("first stream");
    receive(&mut stage, ClipboardPdu::FileContentsRequest(duplicate));
    let rejected = worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("duplicate stream");
    assert_eq!(file_response(&rejected.frames[0]), (15, Vec::new(), true));
    let following = FileContentsRequest {
        stream_id: 16,
        index: 2,
        flags: FileContentsFlags::SIZE,
        position: 0,
        requested_size: 8,
        data_id: None,
    };
    receive(&mut stage, ClipboardPdu::FileContentsRequest(following));
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("following stream");
    assert_eq!(
        file_response(&next_frame(&mut stage, &mut manager, &events).await),
        (16, 6u64.to_le_bytes().to_vec(), false)
    );
    let oversized = FileContentsRequest {
        stream_id: 13,
        index: 2,
        flags: FileContentsFlags::RANGE,
        position: 0,
        requested_size: 4 * 1024 * 1024 + 1,
        data_id: None,
    };
    receive(&mut stage, ClipboardPdu::FileContentsRequest(oversized));
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("oversized read");
    assert_eq!(
        file_response(&next_frame(&mut stage, &mut manager, &events).await),
        (13, Vec::new(), true)
    );
    let stale = FileContentsRequest {
        stream_id: 14,
        index: 2,
        flags: FileContentsFlags::SIZE,
        position: 0,
        requested_size: 8,
        data_id: None,
    };
    receive(&mut stage, ClipboardPdu::FileContentsRequest(stale));
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("stale read");
    let newer = temp.path().join("newer.txt");
    fs::write(&newer, b"new").expect("new file");
    manager
        .begin_local(&mut stage, vec![newer], None)
        .expect("new copy");
    assert_eq!(
        file_response(&next_frame(&mut stage, &mut manager, &events).await),
        (14, Vec::new(), true)
    );
    close.cancel();
    manager.shutdown().await.expect("worker shutdown");
}

/// The actual FormatListResponse object is processed by the backend before any drag-and-drop operations can occur. If the request is rejected, no paste operation will take place.
#[cfg(windows)]
#[tokio::test]
async fn rdp_cliprdr_protocol_drop_ack_and_fail() {
    let temp = tempfile::tempdir().expect("temp");
    let file = temp.path().join("file.txt");
    fs::write(&file, b"data").expect("file");
    let (mut stage, mut manager, events, mut metadata, close) =
        setup(temp.path().join("cache")).await;
    manager
        .begin_local(&mut stage, vec![file.clone()], Some((120, 230)))
        .expect("drop");
    let _advertisement = next_frame(&mut stage, &mut manager, &events).await;
    receive(
        &mut stage,
        ClipboardPdu::FormatListResponse(FormatListResponse::Ok),
    );
    let drained = worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("ack");
    assert!(matches!(
        drained.input.as_slice(),
        [
            RdpInputCommand::MouseMove { x: 120, y: 230 },
            RdpInputCommand::MouseButton {
                button: RdpMouseButton::Left,
                pressed: true,
                ..
            },
            RdpInputCommand::MouseButton {
                button: RdpMouseButton::Left,
                pressed: false,
                ..
            },
            ..
        ]
    ));
    assert_eq!(drained.input.len(), 7);
    let mut translator = RdpInputTranslator::default();
    let encoded = drained
        .input
        .iter()
        .flat_map(|command| translator.translate(command).expect("input"))
        .collect::<Vec<_>>();
    assert_eq!(encoded.len(), 7);
    assert!(
        matches!(&encoded[0], FastPathInputEvent::MouseEvent(mouse) if mouse.flags.contains(PointerFlags::MOVE) && (mouse.x_position, mouse.y_position) == (120, 230))
    );
    assert!(
        matches!(&encoded[1], FastPathInputEvent::MouseEvent(mouse) if mouse.flags.contains(PointerFlags::DOWN | PointerFlags::LEFT_BUTTON))
    );
    assert!(
        matches!(&encoded[2], FastPathInputEvent::MouseEvent(mouse) if mouse.flags == PointerFlags::LEFT_BUTTON)
    );
    assert_eq!(
        &encoded[3..],
        &[
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1d),
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x2f),
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x2f),
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1d),
        ]
    );
    manager
        .begin_local(&mut stage, vec![file], Some((1, 2)))
        .expect("second drop");
    let _advertisement = next_frame(&mut stage, &mut manager, &events).await;
    receive(
        &mut stage,
        ClipboardPdu::FormatListResponse(FormatListResponse::Fail),
    );
    let drained = worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("reject");
    assert!(drained.input.is_empty());
    assert!(metadata.clipboard_ready, "拖放失败不能误报通道已断开");
    close.cancel();
    manager.shutdown().await.expect("worker shutdown");
}

/// When non-Windows platforms do not support file stream functionality, local file copying and dragging operations should fail immediately upon initiation. The system will not scan the disk or wait for any notifications.
///
/// @author kongweiguang
#[cfg(not(windows))]
#[tokio::test]
async fn rdp_cliprdr_protocol_non_windows_rejects_local_file_copy_early() {
    use ironrdp_cliprdr::backend::CliprdrBackend;
    use kerminal_application::PublicErrorCode;

    assert!(!cliprdr::TextClipboardBackend::supports_file_clipboard());
    assert!(
        cliprdr::TextClipboardBackend::default()
            .client_capabilities()
            .is_empty()
    );

    let temp = tempfile::tempdir().expect("temp");
    let file = temp.path().join("file.txt");
    fs::write(&file, b"data").expect("file");
    let (mut stage, mut manager, _events, _metadata, close) =
        setup(temp.path().join("cache")).await;

    let copy_error = manager
        .begin_local(&mut stage, vec![file.clone()], None)
        .expect_err("non-Windows local file copy must be rejected early");
    assert_eq!(
        copy_error.public_code(),
        PublicErrorCode::CapabilityNotSupported
    );

    let drop_error = manager
        .begin_local(&mut stage, vec![file], Some((120, 230)))
        .expect_err("non-Windows file drop must be rejected early");
    assert_eq!(
        drop_error.public_code(),
        PublicErrorCode::CapabilityNotSupported
    );

    close.cancel();
    manager.shutdown().await.expect("worker shutdown");
}
