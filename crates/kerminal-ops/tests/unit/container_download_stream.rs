//! A finished container archive reader may still receive trailing SSH data; the real unpack receipt must be verified first.
//!
//! @author kongweiguang

use std::{io, path::PathBuf};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::send_archive_chunk;

/// Tar padding arriving after a successfully unpacked reader closes must not be misjudged as an unpack failure.
///
/// @author kongweiguang
#[tokio::test]
async fn trailing_archive_bytes_use_successful_extractor_receipt() {
    let (sender, receiver) = mpsc::channel(1);
    drop(receiver);
    let expected = PathBuf::from("staged-file");
    let result = expected.clone();
    let mut extractor = Some(tokio::spawn(async move { Ok(result) }));
    let actual = send_archive_chunk(
        &sender,
        &mut extractor,
        vec![0; 1024],
        &CancellationToken::new(),
    )
    .await
    .expect("finished extractor permits trailing archive bytes");
    assert_eq!(actual, Some(expected));
    assert!(extractor.is_none(), "completion is consumed exactly once");
}

/// The same channel close originating from a corrupted archive must preserve the unpack error; not every close means success.
///
/// @author kongweiguang
#[tokio::test]
async fn closed_reader_preserves_extractor_error() {
    let (sender, receiver) = mpsc::channel(1);
    drop(receiver);
    let mut extractor = Some(tokio::spawn(async {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid archive",
        ))
    }));
    let error = send_archive_chunk(
        &sender,
        &mut extractor,
        vec![0; 512],
        &CancellationToken::new(),
    )
    .await
    .expect_err("a failed extractor must not be accepted");
    assert_eq!(
        error.public_message(),
        "容器 tar 归档不完整或包含不安全路径"
    );
    assert!(extractor.is_none(), "failed completion is consumed once");
}
