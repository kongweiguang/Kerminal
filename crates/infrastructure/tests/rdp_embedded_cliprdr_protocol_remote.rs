//! 使用真实 CliprdrClient 与会话文件调度验证协议。
//!
//! @author kongweiguang

#[macro_use]
#[path = "rdp_embedded_cliprdr_support.rs"]
mod support;
rdp_cliprdr_harness!();

/// 远端文件列表经真实通道请求 SIZE 和分块，完成后发布顶层本机路径事件。
#[cfg(windows)]
#[tokio::test]
async fn rdp_cliprdr_protocol_remote_download_publishes_completed_files() {
    let temp = tempfile::tempdir().expect("temp");
    let root = temp.path().join("cache");
    let (mut stage, mut manager, events, mut metadata, close) = setup(root).await;
    let mut subscription = events.subscribe().expect("events");
    let (sender, mut receiver) = tokio::sync::oneshot::channel();
    let event_task = tokio::spawn(async move {
        loop {
            match subscription
                .recv(CancellationToken::new())
                .await
                .expect("event")
            {
                Some(RdpSessionEvent::ClipboardFilesReceived { count, paths }) => {
                    let _ = sender.send((count, paths));
                    break;
                }
                Some(_) => {}
                None => panic!("closed before files"),
            }
        }
    });
    let format = ClipboardFormatId::new(0xc123);
    let formats = [ClipboardFormat::new(format).with_name(ClipboardFormatName::FILE_LIST)];
    let list = FormatList::new_unicode(&formats, true).expect("format list");
    receive(&mut stage, ClipboardPdu::FormatList(list));
    let request = worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("request file list");
    assert!(!request.frames.is_empty());
    let descriptors = PackedFileList {
        files: vec![
            FileDescriptor::new("目录").with_attributes(ClipboardFileAttributes::DIRECTORY),
            FileDescriptor::new("file.bin").with_relative_path("目录"),
        ],
    };
    let data = FormatDataResponse::new_file_list(&descriptors).expect("file list");
    receive(&mut stage, ClipboardPdu::FormatDataResponse(data));
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("start download");
    let content = (0..70_000)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    let mut chunks = 0;
    let mut checked_stale = false;
    let (count, paths) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(result) = receiver.try_recv() {
                break result;
            }
            for frame in manager
                .poll(&mut stage, &events, RdpSessionPhase::Connected)
                .expect("poll")
            {
                if frame.is_empty() {
                    continue;
                }
                let request = file_request(&frame);
                assert_eq!(request.index, 1);
                let response = if request.flags == FileContentsFlags::SIZE {
                    let generation = stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .expect("channel")
                        .downcast_backend_mut::<cliprdr::TextClipboardBackend>()
                        .expect("backend")
                        .current_generation();
                    manager
                        .remote_response(
                            generation,
                            FileContentsResponse::new_size_response(request.stream_id + 1000, 1),
                        )
                        .expect("ignore stale stream");
                    checked_stale = true;
                    FileContentsResponse::new_size_response(request.stream_id, content.len() as u64)
                } else {
                    chunks += 1;
                    assert!(request.requested_size <= 64 * 1024);
                    let start = request.position as usize;
                    let end = start + request.requested_size as usize;
                    FileContentsResponse::new_data_response(
                        request.stream_id,
                        content[start..end].to_vec(),
                    )
                };
                receive(&mut stage, ClipboardPdu::FileContentsResponse(response));
                worker_clipboard::drain(
                    &mut stage,
                    &mut metadata,
                    &events,
                    RdpSessionPhase::Connected,
                    &mut manager,
                )
                .await
                .expect("deliver chunk");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("download deadline");
    assert_eq!(count, 2);
    assert_eq!(paths.len(), 1);
    assert_eq!(chunks, 2);
    assert!(checked_stale);
    assert_eq!(
        fs::read(paths[0].join("file.bin")).expect("downloaded"),
        content
    );
    let generation = stage
        .get_svc_processor_mut::<CliprdrClient>()
        .expect("channel")
        .downcast_backend_mut::<cliprdr::TextClipboardBackend>()
        .expect("backend")
        .current_generation();
    manager
        .begin_local(&mut stage, paths.clone(), None)
        .expect("clipboard echo");
    assert_eq!(
        stage
            .get_svc_processor_mut::<CliprdrClient>()
            .expect("channel")
            .downcast_backend_mut::<cliprdr::TextClipboardBackend>()
            .expect("backend")
            .current_generation(),
        generation
    );
    event_task.await.expect("event task");
    close.cancel();
    manager.shutdown().await.expect("worker shutdown");
}

/// 不安全名称在上游清洗前被替换为失败响应，通道随后仍可处理正常文本。
#[cfg(windows)]
#[tokio::test]
async fn rdp_cliprdr_protocol_raw_rejection_keeps_clipboard_channel_usable() {
    let temp = tempfile::tempdir().expect("temp");
    let (mut stage, mut manager, events, mut metadata, close) =
        setup(temp.path().join("cache")).await;
    let mut subscription = events.subscribe().expect("events");
    let format = ClipboardFormatId::new(0xc123);
    let formats = [ClipboardFormat::new(format).with_name(ClipboardFormatName::FILE_LIST)];
    receive(
        &mut stage,
        ClipboardPdu::FormatList(FormatList::new_unicode(&formats, true).expect("format list")),
    );
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("request file list");
    assert!(
        stage
            .get_svc_processor_mut::<CliprdrClient>()
            .expect("channel")
            .downcast_backend_mut::<cliprdr::TextClipboardBackend>()
            .expect("backend")
            .expecting_file_response()
    );
    let list = PackedFileList {
        files: vec![FileDescriptor::new("../evil.txt")],
    };
    let response = FormatDataResponse::new_file_list(&list).expect("malicious list");
    let original =
        incoming_frame(&encode_vec(&ClipboardPdu::FormatDataResponse(response)).expect("PDU"));
    let mut gate = cliprdr_raw_frames::RawClipboardGate::default();
    let cliprdr_raw_frames::RawFrameDecision::Forward { frames, rejected } =
        gate.push(original.clone(), true).expect("gate")
    else {
        panic!("complete")
    };
    assert!(rejected);
    assert_ne!(frames[0], original);
    let mut image = DecodedImage::new(PixelFormat::BgrA32, 640, 480);
    stage
        .process(&mut image, Action::X224, &frames[0], None)
        .expect("failure PDU");
    let drained = worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("file failure");
    assert!(drained.input.is_empty());
    assert!(
        metadata.clipboard_ready,
        "文件拒绝不应标记整个剪贴板通道不可用"
    );
    assert!(
        !stage
            .get_svc_processor_mut::<CliprdrClient>()
            .expect("channel")
            .downcast_backend_mut::<cliprdr::TextClipboardBackend>()
            .expect("backend")
            .expecting_file_response()
    );
    let text_format = [ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)];
    receive(
        &mut stage,
        ClipboardPdu::FormatList(FormatList::new_unicode(&text_format, true).expect("text format")),
    );
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("text request");
    receive(
        &mut stage,
        ClipboardPdu::FormatDataResponse(FormatDataResponse::new_unicode_string("still working")),
    );
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("text response");
    let text = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(RdpSessionEvent::ClipboardTextReceived(text)) = subscription
                .recv(CancellationToken::new())
                .await
                .expect("event")
            {
                break text;
            }
        }
    })
    .await
    .expect("text event");
    assert_eq!(text, "still working");
    assert!(!temp.path().join("cache").exists());
    close.cancel();
    manager.shutdown().await.expect("worker shutdown");
}

/// 旧远端下载的延迟取消不能取消随后开始的本地文件扫描。
#[cfg(windows)]
#[tokio::test]
async fn rdp_cliprdr_protocol_stale_cancel_does_not_abort_new_local_copy() {
    let temp = tempfile::tempdir().expect("temp");
    let (mut stage, mut manager, events, mut metadata, close) =
        setup(temp.path().join("cache")).await;
    let format = ClipboardFormatId::new(0xc123);
    let formats = [ClipboardFormat::new(format).with_name(ClipboardFormatName::FILE_LIST)];
    receive(
        &mut stage,
        ClipboardPdu::FormatList(FormatList::new_unicode(&formats, true).expect("file format")),
    );
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("file request");
    let list = PackedFileList {
        files: vec![FileDescriptor::new("remote.txt").with_file_size(4)],
    };
    receive(
        &mut stage,
        ClipboardPdu::FormatDataResponse(FormatDataResponse::new_file_list(&list).expect("list")),
    );
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("start download");
    let _old_request = file_request(&next_frame(&mut stage, &mut manager, &events).await);
    let text = [ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)];
    receive(
        &mut stage,
        ClipboardPdu::FormatList(FormatList::new_unicode(&text, true).expect("text format")),
    );
    let file = temp.path().join("fresh.txt");
    fs::write(&file, b"fresh").expect("new local file");
    manager
        .begin_local(&mut stage, vec![file], None)
        .expect("new local copy");
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("stale cancel");
    let _advertisement = next_frame(&mut stage, &mut manager, &events).await;
    let messages = receive(
        &mut stage,
        ClipboardPdu::FormatDataRequest(FormatDataRequest {
            format: ClipboardFormatId::new(0xc0fe),
        }),
    );
    assert_eq!(messages.len(), 1);
    let bytes = messages[0].encode_unframed_pdu().expect("format response");
    let ClipboardPdu::FormatDataResponse(response) =
        decode::<ClipboardPdu<'_>>(&bytes).expect("PDU")
    else {
        panic!("file list")
    };
    assert_eq!(
        response.to_file_list().expect("list").files[0].name,
        "fresh.txt"
    );
    close.cancel();
    manager.shutdown().await.expect("worker shutdown");
}

/// 超大文件内容转换为当前 stream 的失败后，未完成批次被清理且文本通道仍可用。
#[cfg(windows)]
#[tokio::test]
async fn rdp_cliprdr_protocol_oversized_content_aborts_batch_without_disconnect() {
    let temp = tempfile::tempdir().expect("temp");
    let root = temp.path().join("cache");
    let (mut stage, mut manager, events, mut metadata, close) = setup(root.clone()).await;
    let mut subscription = events.subscribe().expect("events");
    let format = ClipboardFormatId::new(0xc123);
    let formats = [ClipboardFormat::new(format).with_name(ClipboardFormatName::FILE_LIST)];
    receive(
        &mut stage,
        ClipboardPdu::FormatList(FormatList::new_unicode(&formats, true).expect("file format")),
    );
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("file request");
    let list = PackedFileList {
        files: vec![FileDescriptor::new("remote.txt").with_file_size(4)],
    };
    receive(
        &mut stage,
        ClipboardPdu::FormatDataResponse(FormatDataResponse::new_file_list(&list).expect("list")),
    );
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("start download");
    let request = file_request(&next_frame(&mut stage, &mut manager, &events).await);
    let session = fs::read_dir(&root)
        .expect("cache root")
        .next()
        .expect("session")
        .expect("entry")
        .path();
    let batch = fs::read_dir(&session)
        .expect("session")
        .next()
        .expect("batch")
        .expect("entry")
        .path();
    let pdu = ClipboardPdu::FileContentsResponse(FileContentsResponse::new_data_response(
        request.stream_id,
        vec![1],
    ));
    let mut gate = cliprdr_raw_frames::RawClipboardGate::default();
    let cliprdr_raw_frames::RawFrameDecision::Forward { frames, rejected } = gate
        .push_oversized_content(
            incoming_frame(&encode_vec(&pdu).expect("PDU")),
            request.stream_id,
        )
        .expect("gate")
    else {
        panic!("complete")
    };
    assert!(rejected);
    let mut image = DecodedImage::new(PixelFormat::BgrA32, 640, 480);
    stage
        .process(&mut image, Action::X224, &frames[0], None)
        .expect("failure PDU");
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("deliver failure");
    tokio::time::timeout(Duration::from_secs(5), async {
        while batch.exists() {
            manager
                .poll(&mut stage, &events, RdpSessionPhase::Connected)
                .expect("poll cleanup");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cleanup deadline");
    assert!(metadata.clipboard_ready);
    let formats = [ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)];
    receive(
        &mut stage,
        ClipboardPdu::FormatList(FormatList::new_unicode(&formats, true).expect("text format")),
    );
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("text request");
    receive(
        &mut stage,
        ClipboardPdu::FormatDataResponse(FormatDataResponse::new_unicode_string(
            "after oversized file",
        )),
    );
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("text response");
    let text = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(RdpSessionEvent::ClipboardTextReceived(text)) = subscription
                .recv(CancellationToken::new())
                .await
                .expect("event")
            {
                break text;
            }
        }
    })
    .await
    .expect("text event");
    assert_eq!(text, "after oversized file");
    close.cancel();
    manager.shutdown().await.expect("worker shutdown");
}

/// 非 Windows 平台未通告文件流能力时，即使远端广播混合或纯文件列表，也不请求文件且保留文本剪贴板可用。
///
/// @author kongweiguang
#[cfg(not(windows))]
#[tokio::test]
async fn rdp_cliprdr_protocol_non_windows_ignores_remote_file_list_and_keeps_text_usable() {
    let temp = tempfile::tempdir().expect("temp");
    let (mut stage, mut manager, events, mut metadata, close) =
        setup(temp.path().join("cache")).await;
    let mut subscription = events.subscribe().expect("events");
    let format = ClipboardFormatId::new(0xc123);
    let formats = [
        ClipboardFormat::new(format).with_name(ClipboardFormatName::FILE_LIST),
        ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
    ];
    receive(
        &mut stage,
        ClipboardPdu::FormatList(FormatList::new_unicode(&formats, true).expect("mixed list")),
    );
    let drained = worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("drain mixed list");
    assert!(
        !stage
            .get_svc_processor_mut::<CliprdrClient>()
            .expect("channel")
            .downcast_backend_mut::<cliprdr::TextClipboardBackend>()
            .expect("backend")
            .expecting_file_response(),
        "非 Windows 不应请求远端 FileGroupDescriptorW"
    );
    assert!(
        !drained.frames.is_empty(),
        "混合列表中的文本格式仍应发起请求"
    );
    receive(
        &mut stage,
        ClipboardPdu::FormatDataResponse(FormatDataResponse::new_unicode_string("mixed text ok")),
    );
    worker_clipboard::drain(
        &mut stage,
        &mut metadata,
        &events,
        RdpSessionPhase::Connected,
        &mut manager,
    )
    .await
    .expect("drain text response");
    let text = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(RdpSessionEvent::ClipboardTextReceived(text)) = subscription
                .recv(CancellationToken::new())
                .await
                .expect("event")
            {
                break text;
            }
        }
    })
    .await
    .expect("text event");
    assert_eq!(text, "mixed text ok");
    assert!(!temp.path().join("cache").exists());
    close.cancel();
    manager.shutdown().await.expect("worker shutdown");
}
