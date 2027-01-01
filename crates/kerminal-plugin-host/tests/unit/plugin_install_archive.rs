//! The path for archiving plugins, the boundaries of entries, and the verification of streaming summaries should be consistent with regression.
//! @author kongweiguang

use flate2::{Compression, write::GzEncoder};
use kerminal_application::AppError;
use std::io::{Cursor, Read, Write};
use tokio_util::sync::CancellationToken;

use super::{ArchiveExpectation, unpack_stream, unpack_verified};

/// Only the unvalidated decompression entry is used for testing purposes. In production
/// installations, the `unpack_verified` path is always used. This entry is kept within the testing
/// module, ensuring that unauthenticated paths are not included in the final product. Additionally,
/// the cfg(test) entry is avoided in the src directory.
fn unpack(
    archive_path: &std::path::Path,
    destination: &std::path::Path,
    cancellation: &CancellationToken,
) -> Result<(), AppError> {
    let file = std::fs::File::open(archive_path)
        .map_err(|e| AppError::infrastructure_with_source("读取插件安装包失败", e))?;
    unpack_stream(file, destination, cancellation, None)
}

/// The uncompressed tar file that contains the original header structure allows for testing dangerous paths that normal builders would automatically reject.
fn raw_tar(entries: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (name, kind, bytes) in entries {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(*kind);
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        let name_bytes = name.as_bytes();
        header.as_mut_bytes()[..name_bytes.len()].copy_from_slice(name_bytes);
        header.set_cksum();
        tar.append(&header, Cursor::new(*bytes)).expect("tar entry");
    }
    tar.into_inner().expect("tar finish")
}

/// Compress a segment of bytes using gzip to create a complete member.
fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes).expect("gzip write");
    encoder.finish().expect("gzip finish")
}

/// Construct a single-member gzip tar archive, ensuring it matches the input format of existing use cases.
fn archive(entries: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
    gzip(&raw_tar(entries))
}

/// Multi-member gzip compression: The same legal tar archive is split into two parts, and each part is compressed separately. Both parts are considered to be part of the overall archive.
///
/// The splitting point must be located within the entry’s data area; it cannot extend beyond the
/// last 1024 bytes. When tar encounters a zero block, it consumes it and terminates the processing.
/// The final check ensures that there are still complete zero blocks after the termination block.
/// If the termination block is divided into two parts of 512 bytes each, it’s still possible to
/// meet the requirements. However, if the remaining part is less than 512 bytes, it may lead to
/// misidentifying a valid archive as one with an incomplete termination block. Here, the splitting
/// points are determined based on half the length of the text after removing the termination block,
/// ensuring that the termination block remains intact in the second member of the archive.
fn multi_member_gzip(entries: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
    let raw = raw_tar(entries);
    // The raw_tar file has a fixed ending block of 1024 bytes at the end. The actual content of the file is calculated as follows: total length – 1024. Then, the value is rounded to the nearest multiple of 512.
    let body = raw.len().saturating_sub(1024);
    let split = (body / 2 / 512) * 512;
    assert!(split > 0 && split < body, "样本正文应足够分成两个非空成员");
    let mut bytes = gzip(&raw[..split]);
    bytes.extend_from_slice(&gzip(&raw[split..]));
    bytes
}

/// Each sample uses an isolated directory to prevent residual files from affecting subsequent collision results.
fn attempt(bytes: &[u8]) -> bool {
    let root = tempfile::tempdir().expect("temporary root");
    let source = root.path().join("package.kplugin");
    std::fs::write(&source, bytes).expect("write archive");
    let destination = root.path().join("extract");
    std::fs::create_dir(&destination).expect("extract directory");
    unpack(&source, &destination, &CancellationToken::new()).is_ok()
}

/// Calculate the SHA-256 hash of the bytes and output the result in lowercase hexadecimal format, which is consistent with the persistence to disk format of the signature directory.
fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    kerminal_storage::encode_lower_hex(&hasher.finalize())
}

/// A convenient encapsulation of unpack_verified: constructs the expected value based on the given bytes and returns a complete error for precise assertion.
fn run_verified(bytes: &[u8], size: u64, sha256: &str, cancelled: bool) -> Result<(), AppError> {
    let root = tempfile::tempdir().expect("temporary root");
    let source = root.path().join("package.kplugin");
    std::fs::write(&source, bytes).expect("write archive");
    let destination = root.path().join("extract");
    std::fs::create_dir(&destination).expect("extract directory");
    let cancellation = CancellationToken::new();
    if cancelled {
        cancellation.cancel();
    }
    let expected = ArchiveExpectation {
        size,
        sha256: sha256.to_string(),
    };
    unpack_verified(&source, &destination, &cancellation, &expected)
}

/// Convenient encapsulation: Use use cases that only concern success or failure.
fn attempt_verified(bytes: &[u8], size: u64, sha256: &str, cancelled: bool) -> bool {
    run_verified(bytes, size, sha256, cancelled).is_ok()
}

/// Controlled reader: Called once after each `read` invocation, allowing testing to precisely trigger cancellation during read intervals.
struct StepReader<'a> {
    data: Cursor<Vec<u8>>,
    after_read: &'a dyn Fn(usize),
}
impl Read for StepReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.data.read(buf)?;
        (self.after_read)(read);
        Ok(read)
    }
}

/// Directly drives the shared core, allowing the injection of controlled compression sources and specified cancel tokens for use in reading gaps during regression.
fn run_stream_with<R: Read>(
    source: R,
    size: u64,
    sha256: &str,
    cancellation: &CancellationToken,
) -> Result<(), AppError> {
    let root = tempfile::tempdir().expect("temporary root");
    let destination = root.path().join("extract");
    std::fs::create_dir(&destination).expect("extract directory");
    let expected = ArchiveExpectation {
        size,
        sha256: sha256.to_string(),
    };
    unpack_stream(source, &destination, cancellation, Some(&expected))
}

/// Normal nested files should be able to be decompressed. Dangerous entries, however, cannot rely on the platform’s file system to automatically reject them.
#[test]
fn archive_rejects_traversal_links_and_case_collisions() {
    assert!(attempt(&archive(&[(
        "views/editor.json",
        tar::EntryType::Regular,
        b"{}"
    )])));
    for entries in [
        vec![("../escape", tar::EntryType::Regular, b"x".as_slice())],
        vec![("folder\\escape", tar::EntryType::Regular, b"x".as_slice())],
        vec![("CON.txt", tar::EntryType::Regular, b"x".as_slice())],
        vec![("link", tar::EntryType::Symlink, b"".as_slice())],
        vec![
            ("Foo/a", tar::EntryType::Regular, b"a".as_slice()),
            ("foo/b", tar::EntryType::Regular, b"b".as_slice()),
        ],
        vec![
            ("file", tar::EntryType::Regular, b"a".as_slice()),
            ("file/child", tar::EntryType::Regular, b"b".as_slice()),
        ],
    ] {
        assert!(!attempt(&archive(&entries)));
    }
}

/// If the gzip verification header is not read properly, the truncated data cannot be considered to have been successfully decompressed.
#[test]
fn archive_rejects_truncated_gzip() {
    let mut bytes = archive(&[("data.txt", tar::EntryType::Regular, b"data")]);
    bytes.truncate(bytes.len() - 5);
    assert!(!attempt(&bytes));
}

/// When the content matches expectations, it is necessary to ensure that the decompression process succeeds, and that the specified path is accessible.
#[test]
fn verified_accepts_matching_archive() {
    let bytes = archive(&[
        ("plugin.json", tar::EntryType::Regular, b"{}".as_slice()),
        (
            "bin/tool.sh",
            tar::EntryType::Regular,
            b"#!/bin/sh\n".as_slice(),
        ),
    ]);
    assert!(attempt_verified(
        &bytes,
        bytes.len() as u64,
        &digest(&bytes),
        false
    ));
}

/// Abstract: If the digest is calculated based on the compressed byte stream, and the content is correct but the expected digest is incorrect, the request must be rejected, and no success should be returned.
#[test]
fn verified_rejects_wrong_digest() {
    let bytes = archive(&[("data.txt", tar::EntryType::Regular, b"payload")]);
    let mut wrong = digest(&bytes);
    // The summary is constructed by flipping the first character, resulting in a unique and properly formatted summary.
    wrong.replace_range(0..1, if wrong.starts_with('0') { "1" } else { "0" });
    assert!(!attempt_verified(&bytes, bytes.len() as u64, &wrong, false));
}

/// If the expected size of the compressed stream does not match the actual length of the compressed data, a refusal should be made to prevent any mismatches between the signature directory and the actual package content.
#[test]
fn verified_rejects_wrong_size() {
    let bytes = archive(&[("data.txt", tar::EntryType::Regular, b"payload")]);
    assert!(!attempt_verified(
        &bytes,
        bytes.len() as u64 + 1,
        &digest(&bytes),
        false
    ));
    assert!(!attempt_verified(
        &bytes,
        bytes.len() as u64 - 1,
        &digest(&bytes),
        false
    ));
}

/// Regardless of the expectations, truncated archives cannot be validated properly. Either the gzip CRC check fails, or the tar file header verification fails.
#[test]
fn verified_rejects_truncated_stream() {
    let mut bytes = archive(&[("data.txt", tar::EntryType::Regular, b"data")]);
    bytes.truncate(bytes.len() - 5);
    // Using the truncated data itself as an expectation also fails, thereby preventing attackers from manipulating the expected values based on corrupted streams.
    assert!(!attempt_verified(
        &bytes,
        bytes.len() as u64,
        &digest(&bytes),
        false
    ));
}

/// Any invalid trailer appended after the gzip member must be rejected during the trailer verification phase. The summary comparison cannot proceed before the trailer verification is completed.
#[test]
fn verified_rejects_corrupt_trailing_garbage() {
    let mut bytes = archive(&[("data.txt", tar::EntryType::Regular, b"data")]);
    bytes.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
    assert!(!attempt_verified(
        &bytes,
        bytes.len() as u64,
        &digest(&bytes),
        false
    ));
}

/// Non-zero decompression parts that occur after the end of the tar archive, within the same gzip member, must be rejected.
///
/// Different from the scenario where “garbage is appended to the gzip-compressed files after the
/// members are extracted”: In this case, non-zero bytes are placed within the decompressed tar
/// stream before being compressed as a whole. The compression process and CRC check are completely
/// legitimate. Only a careful examination of the end of the tar file would reveal any undeclared
/// content. Thus, it can be determined that the condition “undeclared content present at the end of
/// the archive” is satisfied. The expected results are calculated based on the actual number of
/// compressed bytes, thereby eliminating any interference from the digest.
#[test]
fn verified_rejects_nonzero_tail_inside_member() {
    // Legal entries + an end block, followed by another non-zero block. All these elements are placed within the same gzip container.
    let mut raw = raw_tar(&[("data.txt", tar::EntryType::Regular, b"data")]);
    raw.extend_from_slice(&[0x7fu8; 512]);
    let bytes = gzip(&raw);
    let error = run_verified(&bytes, bytes.len() as u64, &digest(&bytes), false)
        .expect_err("成员内非零尾部必须失败");
    match &error {
        AppError::Invalid { context } => {
            assert_eq!(*context, "插件归档尾部含未声明内容");
        }
        other => panic!("非零尾部必须报尾部内容错误，实际：{other:?}"),
    }
}

/// Archives that are block-aligned but lack the appropriate end-block marker at the end must be rejected, even if those last 1024 bytes are exactly zero.
///
/// Construct a 1024-byte data structure consisting solely of zeros, with no end block. The
/// extracted stream consists of a 512-byte header followed by 1024 bytes of zeros. The last 1024
/// bytes are completely zero. If the old checksum is used (only verifying that the last 1024 bytes
/// are zero), it may be misjudged as valid. The expected size and SHA hash should match the actual
/// compressed data size. Any rejection should be based on errors in the format, not the digest
/// itself. The corresponding positive samples (same data, but with the end block included) must
/// pass the validation.
#[test]
fn verified_rejects_block_aligned_archive_without_end_blocks() {
    // 1024 bytes of zeros: When there is no end block, the iteration ends directly at the end of the data. There are no remaining zero blocks at the end.
    let payload = [0u8; 1024];
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(payload.len() as u64);
    header.set_mode(0o644);
    header.as_mut_bytes()[..9].copy_from_slice(b"zero.bin\0");
    header.set_cksum();
    builder
        .append(&header, Cursor::new(payload))
        .expect("tar entry");
    // Using “into_inner” will fill in the end block. In this case, the unprocessed bytes from before the “finish” signal are used for compression using gzip.
    let raw = builder.get_ref().clone();
    // Prerequisite check: The last 1024 bytes of the compressed stream are indeed all zero. This old check mechanism can be exploited.
    assert_eq!(raw.len(), 1536);
    assert!(raw[raw.len() - 1024..].iter().all(|byte| *byte == 0));
    let bytes = gzip(&raw);
    let error = run_verified(&bytes, bytes.len() as u64, &digest(&bytes), false)
        .expect_err("缺少结束块必须失败");
    match &error {
        AppError::Invalid { context } => {
            assert_eq!(*context, "插件归档结束块缺失");
        }
        other => panic!("缺少结束块必须报结束块缺失，实际：{other:?}"),
    }
    // Positive control: After adding the ending block to the data for the same entry, it should still pass the validation. This indicates that the rejection occurs only due to the absence of the ending block.
    let with_end = gzip(&raw_tar(&[("zero.bin", tar::EntryType::Regular, &payload)]));
    assert!(attempt_verified(
        &with_end,
        with_end.len() as u64,
        &digest(&with_end),
        false
    ));
}

/// The multi-member gzip (concatenation) operation should be performed completely, with all steps verified properly. The entire process must succeed.
///
/// The two segments of the compressed file originate from the same valid tar archive. The second segment does not contain a separate tar archive termination block. The overall file should be validated accordingly.
#[test]
fn verified_accepts_multi_member_gzip() {
    let bytes = multi_member_gzip(&[
        ("a.txt", tar::EntryType::Regular, b"first".as_slice()),
        ("b.txt", tar::EntryType::Regular, b"second".as_slice()),
    ]);
    assert!(attempt_verified(
        &bytes,
        bytes.len() as u64,
        &digest(&bytes),
        false
    ));
}

/// The CRC of the second gzip member is damaged, which means the decoding phase must fail. It cannot be allowed to pass through relying on summary comparison as a fallback solution.
#[test]
fn verified_rejects_corrupt_second_member_crc() {
    let mut bytes = multi_member_gzip(&[
        ("a.txt", tar::EntryType::Regular, b"first".as_slice()),
        ("b.txt", tar::EntryType::Regular, b"second".as_slice()),
    ]);
    // The last 8 bytes of a gzip compressed file contain the CRC32 value (4 bytes) plus the ISIZE
    // value (4 bytes). If the fifth byte from the end is flipped, it will only affect the CRC check
    // of the second member, without affecting the compressed data, ISIZE, or the tar structure.
    let last = bytes.len() - 5;
    bytes[last] ^= 0xff;
    assert!(!attempt_verified(
        &bytes,
        bytes.len() as u64,
        &digest(&bytes),
        false
    ));
}

/// When the cancel token is triggered before decompression, the decompression must fail with a clear “Cancelled” error.
#[test]
fn verified_rejects_cancelled() {
    let bytes = archive(&[("data.txt", tar::EntryType::Regular, b"data")]);
    let digest = digest(&bytes);
    let error = run_verified(&bytes, bytes.len() as u64, &digest, true)
        .expect_err("已取消的解压不能返回成功");
    assert!(
        matches!(error, AppError::Cancelled { .. }),
        "取消必须报告 Cancelled 类别，实际：{error:?}"
    );
    // Even when canceled, the input must still be successful. This proves that the failure is due to cancellation rather than the summary itself.
    assert!(attempt_verified(&bytes, bytes.len() as u64, &digest, false));
}

/// Compressed input that exceeds the desired size must fail immediately. A large number of empty
/// gzip members essentially result in no decompression bytes at all. If the compression is allowed
/// to continue indefinitely until the end of the file is reached, then the compressed size can grow
/// beyond the allowable limit. This rate-limiting mechanism should be applied during the reading
/// process.
///
/// The production limit is expected.size+1. After the budget runs out, there is still one byte of
/// trial reading available. Therefore, the underlying delivery stops exactly at expected.size+2.
/// The controlled reader accumulates the total number of bytes delivered and asserts this exact
/// value. At the same time, it asserts that the error is of the Invalid category, which indicates a
/// fixed budget violation. This ensures that the failure is indeed due to a budget violation,
/// rather than any decoding errors.
#[test]
fn verified_rejects_compressed_input_over_limit() {
    use std::cell::Cell;
    // A single empty member occupies approximately 20 bytes. When combined with 64 such members, the total size can exceed 1 KB. However, the expected size should be only 1 byte.
    let empty_member = gzip(&[]);
    let mut bytes = Vec::new();
    for _ in 0..64 {
        bytes.extend_from_slice(&empty_member);
    }
    let expected_size = 1u64;
    assert!(bytes.len() > 512, "样本输入应明显超过期望大小");
    let delivered = Cell::new(0u64);
    let reader = StepReader {
        data: Cursor::new(bytes.clone()),
        after_read: &|read| delivered.set(delivered.get() + read as u64),
    };
    let cancellation = CancellationToken::new();
    let error = run_stream_with(reader, expected_size, &digest(&bytes), &cancellation)
        .expect_err("压缩输入超限必须失败");
    // The error must be an invalid entry that exceeds the budget limit. It cannot be canceled or belong to any other category.
    match &error {
        AppError::Invalid { context } => {
            assert_eq!(*context, "插件归档压缩输入超过限额");
        }
        other => panic!("超限必须报 Invalid 预算错误，实际：{other:?}"),
    }
    // The underlying delivery process stops precisely at a budget of expected_size+2:expected+1. Additionally, there is a one-byte overflow attempt during the read operation.
    assert_eq!(
        delivered.get(),
        expected_size + 2,
        "底层交付应精确命中预算边界"
    );
}

/// Regular decoding errors must be categorized under the “Infrastructure” category. They should not be confused with cases where budgets exceed the allowed limits.
#[test]
fn verified_reports_plain_decode_error_as_infrastructure() {
    // Non-gzip junk data: The MultiGzDecoder fails to parse the headers during the initial decoding process. This is a common decoding error.
    let bytes = vec![0u8; 1024];
    let cancellation = CancellationToken::new();
    let error = run_stream_with(
        Cursor::new(bytes.clone()),
        bytes.len() as u64,
        &digest(&bytes),
        &cancellation,
    )
    .expect_err("垃圾数据必须失败");
    match &error {
        AppError::Infrastructure { context, .. } => {
            assert_eq!(*context, "读取插件归档条目失败");
        }
        other => panic!("普通解码错误不得伪装成预算或取消，实际：{other:?}"),
    }
}

/// The cancel operations that are triggered after reaching the EOF must be captured during the
/// final review: The decode and tar iterations should not be canceled at all. Canceling only when
/// reaching the EOF will ensure that no successful exit is possible afterward.
#[test]
fn verified_cancels_after_eof_before_success() {
    let bytes = archive(&[("data.txt", tar::EntryType::Regular, b"data")]);
    let cancellation = CancellationToken::new();
    // Cancel the process when only 0 bytes are read (EOF): After that, it enters the end-of-file loop, and the entry check must be successful.
    let reader = StepReader {
        data: Cursor::new(bytes.clone()),
        after_read: &|read| {
            if read == 0 {
                cancellation.cancel();
            }
        },
    };
    let error = run_stream_with(reader, bytes.len() as u64, &digest(&bytes), &cancellation)
        .expect_err("EOF 后取消不能返回成功");
    assert!(
        matches!(error, AppError::Cancelled { .. }),
        "EOF 后取消必须报 Cancelled，实际：{error:?}"
    );
}

/// The cancellation of the compression source read interval must be recognized: A single read by
/// MultiGzDecoder may consume a large number of empty gzip members without generating any
/// decompressed bytes. Inner loop iterations may not reach the checkpoint in time; cancellations
/// errors are accurately categorized as “Cancelled”, and no success can be returned after
/// cancellation.
#[test]
fn verified_cancels_between_source_reads() {
    // Multiple empty members: The decoder must read the entire input before it can finish, and cancellation will inevitably occur during the reading gaps.
    let empty_member = gzip(&[]);
    let mut bytes = Vec::new();
    for _ in 0..64 {
        bytes.extend_from_slice(&empty_member);
    }
    let cancellation = CancellationToken::new();
    // Cancel immediately after the first underlying read returns: The next read boundary check must be successful.
    let reader = StepReader {
        data: Cursor::new(bytes),
        after_read: &|_| cancellation.cancel(),
    };
    let error = run_stream_with(reader, u64::MAX, "0".repeat(64).as_str(), &cancellation)
        .expect_err("读取间隙取消不能返回成功");
    assert!(
        matches!(error, AppError::Cancelled { .. }),
        "读取间隙取消必须报 Cancelled，实际：{error:?}"
    );
}

/// If the cancelation occurs before the decompression starts, it is necessary to fail at the first read boundary.
///
/// Note: During the construction of `MultiGzDecoder::new`, the gzip header is parsed immediately,
/// triggering the first read of `HashingReader`. Pre-cancellations are marked as errors here, and
/// do not proceed to the entry loop or final read. The cancellations within the entry loop and
/// after EOF are covered by other use cases.
#[test]
fn verified_rejects_pre_cancelled_at_first_read() {
    // It consists of a gzip header and an empty deflate block. After decompression, it results in 0 bytes, meaning it’s essentially an empty tar file.
    let bytes = gzip(&[]);
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let error = run_stream_with(Cursor::new(bytes), u64::MAX, &"0".repeat(64), &cancellation)
        .expect_err("预取消不能返回成功");
    assert!(
        matches!(error, AppError::Cancelled { .. }),
        "预取消必须报 Cancelled，实际：{error:?}"
    );
}

/// The cancellation during the large-item reading process must be recognized, and it should override the late-stage reading within the entry loop.
///
/// The content of the entry must not be compressible: All zeros or repeated bytes will only result
/// in a few hundred bytes after deflating, which falls within the 32KB pre-reading range of the
/// decoder. There will be no need for a second source read. Here, deterministic pseudo-random bytes
/// are used, and the compressed size still exceeds 64KB significantly. When the total size exceeds
/// 64KB, the cancel operation is performed. At this point, tar is reading the entry content, and
/// the cancel operation is captured by the reading boundary defined by `HashingReader`. This is
/// then mapped to Cancelled in the entry reading path.
#[test]
fn verified_cancels_during_large_entry_read() {
    use std::cell::Cell;
    // Deterministic Pseudo-Randomness: Linear congruence sequences with a compression ratio of nearly 1. Ensures that the input size is significantly larger than 64KB.
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let payload: Vec<u8> = (0..200 * 1024)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u8
        })
        .collect();
    let bytes = archive(&[("big.bin", tar::EntryType::Regular, &payload)]);
    assert!(
        bytes.len() > 128 * 1024,
        "压缩后仍应远超 64KB，实际 {} 字节",
        bytes.len()
    );
    let cancellation = CancellationToken::new();
    let delivered = Cell::new(0u64);
    let reader = StepReader {
        data: Cursor::new(bytes.clone()),
        after_read: &|read| {
            delivered.set(delivered.get() + read as u64);
            if delivered.get() > 64 * 1024 {
                cancellation.cancel();
            }
        },
    };
    let error = run_stream_with(reader, bytes.len() as u64, &digest(&bytes), &cancellation)
        .expect_err("条目读取中取消不能返回成功");
    assert!(
        matches!(error, AppError::Cancelled { .. }),
        "条目读取中取消必须报 Cancelled，实际：{error:?}"
    );
    assert!(
        delivered.get() > 64 * 1024,
        "取消应发生在多次源读取之后，实际交付 {} 字节",
        delivered.get()
    );
}

/// Files saved after the simulated pre-check stage were replaced. The expected content comes from the original package, but the actual extracted content from the replaced package must be rejected.
///
/// The implementation sequence is as follows: first, the files are decompressed and written to the
/// destination directory. Only after a final check confirms that everything is correct will the
/// digest be compared with the actual content. Therefore, the member files of the legitimate
/// replacement package will be saved in the isolated destination directory. In this test, we have
/// set the archiving behavior to “return an error if the digest does not match, without proceeding
/// with the submission”. The responsibility for storing temporary files during the decompression
/// process lies with the caller. Installation orchestration will only proceed with verification and
/// submission after successful completion.
#[test]
fn verified_rejects_swapped_input_after_preflight() {
    let original = archive(&[("data.txt", tar::EntryType::Regular, b"original")]);
    let replaced = archive(&[("data.txt", tar::EntryType::Regular, b"replaced")]);
    let root = tempfile::tempdir().expect("temporary root");
    let source = root.path().join("package.kplugin");
    let destination = root.path().join("extract");
    std::fs::create_dir(&destination).expect("extract directory");
    // During the pre-check phase, the size and summary of the package are calculated based on its original size (this value is equivalent to the value registered in the signature directory).
    let expected = ArchiveExpectation {
        size: original.len() as u64,
        sha256: digest(&original),
    };
    // After the pre-checking process is completed, but before decompression, the attacker replaces the temporary files with another legitimate archive file.
    std::fs::write(&source, &replaced).expect("write swapped archive");
    let cancellation = CancellationToken::new();
    let result = unpack_verified(&source, &destination, &cancellation, &expected);
    let error = result.expect_err("替换后的包不得通过验证");
    assert!(
        matches!(error, AppError::Invalid { .. }),
        "摘要不匹配应报 Invalid 类别，实际：{error:?}"
    );
    // The extracted materials may have already been written to the destination directory. The decision regarding whether to commit these materials lies with the caller. The archiving layer only ensures that failures are handled properly.
    assert!(destination.join("data.txt").exists());
}
