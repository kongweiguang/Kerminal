//! @author kongweiguang

use super::*;

/// Overstepping the limit must be prevented before allocation begins. Any subsequent small-scale writes cannot revive those failed snapshots.
#[test]
fn rejects_over_limit_resize_without_allocating() {
    let mut buffer = Buffer::default();
    assert!(buffer.resize(MAX_PREVIEW_BYTES + 1).is_err());
    assert_eq!(buffer.bytes.capacity(), 0);
    assert!(buffer.resize(1).is_err());
}

/// Negative positioning, integer overflows, and out-of-budget positioning cannot change the position of any valid cursor.
#[test]
fn rejects_invalid_seek_without_changing_position() {
    let mut buffer = Buffer::default();
    buffer.seek(17, STREAM_SEEK_SET).unwrap();
    assert!(buffer.seek(-18, STREAM_SEEK_CUR).is_err());
    assert!(buffer.seek(i64::MAX, STREAM_SEEK_CUR).is_err());
    assert!(
        buffer
            .seek(MAX_PREVIEW_BYTES as i64 + 1, STREAM_SEEK_SET)
            .is_err()
    );
    assert_eq!(buffer.position, 17);
}

/// It’s necessary to directly check the encoder’s header information through the COM vtable. Simply verifying the underlying Vec helper functions isn’t sufficient.
#[test]
fn com_stream_round_trips_after_header_rewrite() {
    let stream: IStream = PreviewStream(Arc::new(Mutex::new(Buffer::default()))).into();
    let mut count = 0;
    let mut output = [0u8; 8];
    // SAFETY: The input, output, and count pointers during testing always cover the specified number of bytes.
    unsafe {
        assert_eq!(
            stream.Write(b"abcdef".as_ptr().cast(), 6, Some(&mut count)),
            S_OK
        );
        assert_eq!(count, 6);
        stream.Seek(0, STREAM_SEEK_SET, None).unwrap();
        assert_eq!(stream.Write(b"PNG".as_ptr().cast(), 3, None), S_OK);
        stream.Seek(0, STREAM_SEEK_SET, None).unwrap();
        assert_eq!(
            stream.Read(output.as_mut_ptr().cast(), 8, Some(&mut count)),
            S_FALSE
        );
    }
    assert_eq!(count, 6);
    assert_eq!(&output[..6], b"PNGdef");
}

/// The write operation at the end of the budget must fail immediately. It is not allowed to expand the capacity or store data of an incorrect length first.
#[test]
fn com_stream_rejects_write_past_budget_before_allocating() {
    let buffer = Arc::new(Mutex::new(Buffer::default()));
    let stream: IStream = PreviewStream(buffer.clone()).into();
    let mut written = 99;
    // SECURITY: Only one byte is required to be entered, which matches the count specified in the “Write” operation. Bound positioning does not involve any allocation of resources.
    unsafe {
        stream
            .Seek(MAX_PREVIEW_BYTES as i64, STREAM_SEEK_SET, None)
            .unwrap();
        assert_eq!(
            stream.Write(b"x".as_ptr().cast(), 1, Some(&mut written)),
            STG_E_MEDIUMFULL
        );
    }
    assert_eq!(written, 0);
    let buffer = buffer.lock().unwrap();
    assert_eq!(buffer.bytes.capacity(), 0);
    assert!(buffer.rejected);
}
