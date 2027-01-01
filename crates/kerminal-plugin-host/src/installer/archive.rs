//! Only restricted versions of gzip and tar formats are accepted; automatic unpacking of tar files is not performed.
//! @author kongweiguang

use flate2::read::MultiGzDecoder;
use kerminal_application::{AppError, AppResult};
use kerminal_plugin_protocol::{
    MAX_PACKAGE_BYTES, MAX_PACKAGE_ENTRIES, MAX_PACKAGE_FILE_BYTES, validate_package_path,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::Path,
};
use tokio_util::sync::CancellationToken;

const MAX_STREAM_BYTES: u64 = MAX_PACKAGE_BYTES + 32 * 1024 * 1024;

/// An error occurred during the decompression and reading process; the mark for cancellation was set. Only type marks are provided, and the public description is uniformly given by the AppError layer.
///
/// If `ErrorKind::Interrupted` is deliberately not used, `read_exact` will treat the interruption
/// as a transient error and retry the operation. Cancellations will be silently ignored. Fixed
/// Other category with independent marker types can bypass the retry logic of decoders, tar, and
/// read_exact. The mapping layer then accurately restores the error to AppError::Cancelled based on
/// the type.
#[derive(Debug)]
struct CancelledRead;

impl std::fmt::Display for CancelledRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("archive read cancelled")
    }
}
impl std::error::Error for CancelledRead {}

/// Error in marking the compressed input budget as exhausted. The number of bytes read should be used for testing and diagnosing purposes to determine the actual maximum reading capacity.
#[derive(Debug)]
struct InputBudgetExceeded {
    counted: u64,
}

impl std::fmt::Display for InputBudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "archive compressed input budget exceeded after {} bytes",
            self.counted
        )
    }
}
impl std::error::Error for InputBudgetExceeded {}

/// The extracted files must be checked for their validity by comparing the file sizes with the corresponding SHA-256 hashes. These values should come from trusted sources, such as the signature directory.
///
/// The byte summary is encoded in lowercase hexadecimal format, which is consistent with the format used by installer::verify_archive for persisting to disk.
pub(super) struct ArchiveExpectation {
    pub(super) size: u64,
    pub(super) sha256: String,
}

/// Even if the compression ratio claimed by gzip is unexpectedly low, it’s still not allowed to indefinitely read through the padding or invalid parts of the tar archive.
struct Bounded<R> {
    inner: R,
    remaining: u64,
    tail: VecDeque<u8>,
    consumed: u64,
}
impl<R: Read> Read for Bounded<R> {
    /// After reaching the limit, try reading one more byte. This will help distinguish between cases where the data has been completely read, and those where there is still content remaining.
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut byte = [0];
            return match self.inner.read(&mut byte)? {
                0 => Ok(0),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "archive stream limit",
                )),
            };
        }
        let limit = buffer.len().min(self.remaining as usize);
        let read = self.inner.read(&mut buffer[..limit])?;
        self.remaining -= read as u64;
        self.consumed += read as u64;
        let tail = if read > 1024 {
            &buffer[read - 1024..read]
        } else {
            &buffer[..read]
        };
        let excess = (self.tail.len() + tail.len()).saturating_sub(1024);
        self.tail.drain(..excess);
        self.tail.extend(tail.iter().copied());
        Ok(read)
    }
}

/// There are transparent counters between files and the gzip decoder, SHA-256 hashing, budget, and cancel layers; the hash generator is held by the call stack.
///
/// It must be inserted below MultiGzDecoder (above the File), not outside the decoder:
/// `read::MultiGzDecoder` outputs decompressed bytes. Only those that are wrapped around the File
/// can be hashed to the actual compressed bytes that enter the decoder. The pre-reading process of
/// BufReader within the decoder also goes through this layer, so the pre-read bytes will also be
/// counted, eliminating the need for an “unread compressed tail” to be skipped. `limit` represents
/// the upper limit of input size obtained by adding 1 to the expected compressed size of the
/// verification path: A large number of empty gzip members can expand the compressed input to any
/// size without generating many decompressed bytes. The MAX_STREAM_BYTES constraint on the
/// decompression side does not apply to the compressed input, and it must be limited during the
/// reading process and failed promptly. Cancel checks are placed at each reading boundary: A single
/// read from MultiGzDecoder may consume a large number of empty members without generating any
/// decompressed bytes. External loops like entry/tail do not reach the checkpoints in time; before
/// each compression source read, the token is checked first. Exceedance and cancellation are raised
/// with exclusive error flags, and Interrupted from read_exact is automatically retried.
struct HashingReader<'a, R> {
    inner: R,
    hasher: &'a mut Sha256,
    counted: &'a mut u64,
    limit: Option<u64>,
    cancellation: &'a CancellationToken,
}
impl<'a, R: Read> HashingReader<'a, R> {
    /// Borrows the caller's stack hasher and counter; when `limit` is `None`, preserves unbounded extraction for unverified archives.
    fn new(
        inner: R,
        hasher: &'a mut Sha256,
        counted: &'a mut u64,
        limit: Option<u64>,
        cancellation: &'a CancellationToken,
    ) -> Self {
        Self {
            inner,
            hasher,
            counted,
            limit,
            cancellation,
        }
    }
}
impl<R: Read> Read for HashingReader<'_, R> {
    /// Each time a certain number of bytes is read, it is hashed and counted accordingly. Before
    /// starting to read, check if cancellation is necessary. If the budget limit is reached, try
    /// reading one byte further. This approach distinguishes between situations where the reading
    /// process has ended and those where there is still content to be read (this is consistent with
    /// the semantics of Bounded limits). Reading is truncated based on the remaining quota, which
    /// is a short-read allowed by the Read semantics. The BufReader inside the decoder will handle
    /// this properly. Once an OS read has been initiated, it cannot be canceled; cancellations can
    /// only take effect during the intervals between reads. This is guaranteed strictly.
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.cancellation.is_cancelled() {
            return Err(io::Error::other(CancelledRead));
        }
        if buffer.is_empty() {
            return Ok(0);
        }
        if let Some(limit) = self.limit {
            if *self.counted >= limit {
                let mut byte = [0u8; 1];
                let extra = self.inner.read(&mut byte)?;
                if extra == 0 {
                    // It is legal to end the processing at the end of the budget limit. Before reaching the EOF, no data beyond the budget limit should be processed; instead, the remaining data should be compared with the summary information.
                    return Ok(0);
                }
                *self.counted = self.counted.saturating_add(1);
                self.hasher.update(byte);
                return Err(io::Error::other(InputBudgetExceeded {
                    counted: *self.counted,
                }));
            }
            let allowed = (limit - *self.counted).min(buffer.len() as u64) as usize;
            let read = self.inner.read(&mut buffer[..allowed])?;
            self.hasher.update(&buffer[..read]);
            *self.counted = self.counted.saturating_add(read as u64);
            return Ok(read);
        }
        let read = self.inner.read(buffer)?;
        self.hasher.update(&buffer[..read]);
        *self.counted = self.counted.saturating_add(read as u64);
        Ok(read)
    }
}

/// All paths and parent directories are registered with both uppercase and lowercase versions, to avoid conflicts with aliases and file directories in Windows operating system.
fn remember_path(
    paths: &mut BTreeMap<String, (String, bool)>,
    path: &str,
    is_dir: bool,
) -> AppResult<()> {
    let parts: Vec<_> = path.split('/').collect();
    for index in 1..=parts.len() {
        let name = parts[..index].join("/");
        let directory = index < parts.len() || is_dir;
        let key = name.to_lowercase();
        match paths.get(&key) {
            Some((original, existing_dir)) if original != &name || !*existing_dir || !directory => {
                return Err(AppError::invalid("插件归档路径冲突"));
            }
            Some(_) => {}
            None => {
                paths.insert(key, (name, directory));
            }
        }
    }
    Ok(())
}

/// It includes a decompression entry that performs stream-based validation using SHA-256 algorithms. This behavior is similar to the decompression path without any expected values. The comparison of the digest is only performed after all checks have been passed.
///
/// The summary and size are calculated based on the compressed data stream that actually enters the
/// gzip decoder. Reading and decompression are performed in the same operation, `File::open`.
/// Therefore, the caller no longer needs to follow a two-step process of verifying the summary
/// first and then reopening the unpacked data. This eliminates the need for temporary storage files
/// to be replaced in between the two operations. The comparison is only performed after all
/// steps—complete decompression, gzip CRC check, and tar completion block verification—are
/// completed. If the comparison fails, an error must be returned. The installation orchestration
/// continues to verify and submit the results only after success. If it fails, the destination
/// directory may already contain some data, which will be cleaned up by the caller along with the
/// temporary storage directory.
pub(super) fn unpack_verified(
    archive_path: &Path,
    destination: &Path,
    cancellation: &CancellationToken,
    expected: &ArchiveExpectation,
) -> AppResult<()> {
    let file = fs::File::open(archive_path)
        .map_err(|e| AppError::infrastructure_with_source("读取插件安装包失败", e))?;
    unpack_stream(file, destination, cancellation, Some(expected))
}

/// Cancel the io errors on the decompression link according to the type of error: Cancel those
/// related to budget overruns for each category, and keep the rest as infrastructure errors. Never
/// use cancellation to mask ordinary I/O failures, nor do it in the opposite direction.
///
/// The input parameter must be of type `owned`:
/// ``infrastructure_with_source`` requires ``E: Error + Send + Sync + 'static``. Borrowing local references cannot meet this requirement. The classification process only borrows resources; when no match is found, the entire process is transferred to another layer. The markers are wrapped in ``io::Error::new``. The standard library’s ``source()`` only returns the origin of the internal error itself, without providing any additional information about the error. Therefore, each layer must check the payload of ``get_ref()`` and then proceed further along ``source()``. `flate2` returns the underlying error as it was received, while `tar` may wrap the error in a `TarError` and attach it to the `source` chain. Both types of markers use `ErrorKind::Other` along with their own specific types, so they won’t be ignored by `read_exact` when retried due to being classified as `Interrupted`.
fn classify_stream_error(context: &'static str, error: io::Error) -> AppError {
    let mut current: Option<&dyn std::error::Error> = Some(&error);
    while let Some(item) = current {
        // The markers associated with io::Error are stored within the get_ref() payload. Other
        // layers (such as TarError) are handled as regular dyn Errors; they attempt to downcast
        // directly to their respective types. Downcasting requires that all items in the error
        // chain originate from the static instance of io::Error, thereby satisfying the
        // requirements for consistency.
        if let Some(io_error) = item.downcast_ref::<io::Error>() {
            if let Some(payload) = io_error.get_ref() {
                if payload.is::<CancelledRead>() {
                    return AppError::cancelled("插件安装已取消");
                }
                if payload.is::<InputBudgetExceeded>() {
                    return AppError::invalid("插件归档压缩输入超过限额");
                }
            }
        } else if item.downcast_ref::<CancelledRead>().is_some() {
            return AppError::cancelled("插件安装已取消");
        } else if item.downcast_ref::<InputBudgetExceeded>().is_some() {
            return AppError::invalid("插件归档压缩输入超过限额");
        }
        current = item.source();
    }
    // Normal errors that do not trigger any flags will retain their entire source code. Diagnostic information will still be logged, rather than being discarded silently.
    AppError::infrastructure_with_source(context, error)
}

/// Archive and decompress shared cores. When the expected value is `None`, no decompression actions are performed; when it is `Some`, streaming validation is enabled.
///
/// The `File` is opened only once. It first passes through the `HashingReader` and then is fed to
/// the `flate2::read::MultiGzDecoder`. The hash layer operates below the decoder, reading out the
/// compressed bytes that are passed to the decoder, including the portion preread by the BufReader
/// within the decoder. After consuming all of the gzip members during the decompression phase, the
/// tar tail check stage continues processing from the same handle until reaching the actual EOF
/// (the prereading also goes through the hash layer). Therefore, all bytes of the file must pass
/// through the hash processor. The gzip concatenation is expanded by the MultiGzDecoder, and each
/// member's CRCs are checked before comparing with the expected values. The generic source is used
/// solely for testing purposes, with controlled readings being provided at the production entrance
/// using `File`.
fn unpack_stream<R: Read>(
    file: R,
    destination: &Path,
    cancellation: &CancellationToken,
    expected: Option<&ArchiveExpectation>,
) -> AppResult<()> {
    let mut hasher = Sha256::new();
    let mut counted = 0u64;
    // The hash layer must be placed directly next to the compression source. When MultiGzDecoder
    // outputs decompressed bytes, any packets placed outside of this boundary will result in
    // incorrect object identification. In the verification process, the expected size is
    // incremented by 1 as the maximum input size for compression. If the input exceeds this limit,
    // the process will fail immediately, but will not attempt to process data beyond EOF. For paths
    // where there is no specified expected size, the compression input is allowed to be unlimited,
    // with the decompression process being limited by MAX_STREAM_BYTES.
    let source = HashingReader::new(
        file,
        &mut hasher,
        &mut counted,
        expected.map(|want| want.size.saturating_add(1)),
        cancellation,
    );
    let reader = Bounded {
        inner: MultiGzDecoder::new(source),
        remaining: MAX_STREAM_BYTES,
        tail: VecDeque::with_capacity(1024),
        consumed: 0,
    };
    let mut archive = tar::Archive::new(reader);
    let mut paths = BTreeMap::new();
    let mut entries_seen = BTreeSet::new();
    let mut count = 0usize;
    let mut total = 0u64;
    for entry in archive
        .entries()
        .map_err(|e| classify_stream_error("读取插件归档失败", e))?
        .raw(true)
    {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件安装已取消"));
        }
        let mut entry = entry.map_err(|e| classify_stream_error("读取插件归档条目失败", e))?;
        count += 1;
        if count > MAX_PACKAGE_ENTRIES {
            return Err(AppError::invalid("插件归档条目超过限额"));
        }
        let kind = entry.header().entry_type();
        if !kind.is_file() && !kind.is_dir() {
            return Err(AppError::invalid("插件归档含不支持的条目"));
        }
        if entry
            .header()
            .link_name()
            .map_err(|_| AppError::invalid("插件归档链接无效"))?
            .is_some()
        {
            return Err(AppError::invalid("插件归档不允许链接"));
        }
        let raw = entry.path_bytes();
        let raw =
            std::str::from_utf8(&raw).map_err(|_| AppError::invalid("插件归档路径编码无效"))?;
        let name = if kind.is_dir() {
            raw.strip_suffix('/').unwrap_or(raw)
        } else {
            raw
        };
        validate_package_path(name).map_err(|_| AppError::invalid("插件归档路径无效"))?;
        if !entries_seen.insert(name.to_lowercase()) {
            return Err(AppError::invalid("插件归档条目重复"));
        }
        remember_path(&mut paths, name, kind.is_dir())?;
        let size = entry.size();
        total = total
            .checked_add(size)
            .ok_or_else(|| AppError::invalid("插件归档大小溢出"))?;
        if size > MAX_PACKAGE_FILE_BYTES
            || total > MAX_PACKAGE_BYTES
            || (kind.is_dir() && size != 0)
        {
            return Err(AppError::invalid("插件归档大小超过限额"));
        }
        let target = destination.join(name);
        if kind.is_dir() {
            fs::create_dir_all(&target)
                .map_err(|e| AppError::infrastructure_with_source("创建插件目录失败", e))?;
            continue;
        }
        let parent = target
            .parent()
            .ok_or_else(|| AppError::invalid("插件归档路径无效"))?;
        fs::create_dir_all(parent)
            .map_err(|e| AppError::infrastructure_with_source("创建插件目录失败", e))?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| AppError::infrastructure_with_source("创建插件文件失败", e))?;
        let mut left = size;
        let mut buffer = [0u8; 65536];
        while left > 0 {
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("插件安装已取消"));
            }
            let wanted = buffer.len().min(left as usize);
            let read = entry
                .read(&mut buffer[..wanted])
                .map_err(|e| classify_stream_error("解压插件文件失败", e))?;
            if read == 0 {
                return Err(AppError::invalid("插件归档文件被截断"));
            }
            output
                .write_all(&buffer[..read])
                .map_err(|e| AppError::infrastructure_with_source("写入插件文件失败", e))?;
            left -= read as u64;
        }
        output
            .sync_all()
            .map_err(|e| AppError::infrastructure_with_source("同步插件文件失败", e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = entry
                .header()
                .mode()
                .map_err(|_| AppError::invalid("插件文件权限无效"))?;
            fs::set_permissions(
                &target,
                fs::Permissions::from_mode(if mode & 0o111 != 0 { 0o755 } else { 0o644 }),
            )
            .map_err(|e| AppError::infrastructure_with_source("设置插件文件权限失败", e))?;
        }
    }
    // Read the end of the gzip file to check the CRC, and reject any non-zero content after the tar
    // end block. Check cancel before each read: empty tar files or extremely short archives will be
    // placed here directly, and cancels cannot be swallowed. Single OS reads cannot be interrupted;
    // cancellations can only be responded to during the intervals between reads. No false claims of
    // reclaiming data during reading are made.
    let mut reader = archive.into_inner();
    // When the tar iteration encounters the first block consisting entirely of zeros, it returns
    // None. Such blocks have already been consumed during the iteration process. A “strict end
    // block” requires that there must be at least one complete zero-block following it. The number
    // of decompressed bytes at the end of the iteration is recorded, allowing for a clear
    // distinction between “zero-blocks consumed during iteration” and “actual end blocks”. This
    // helps prevent mistakenly identifying the last part containing only zeros as an end block.
    let consumed_after_entries = reader.consumed;
    let mut buffer = [0u8; 65536];
    loop {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件安装已取消"));
        }
        let read = reader
            .read(&mut buffer)
            .map_err(|e| classify_stream_error("验证插件归档尾部失败", e))?;
        if read == 0 {
            break;
        }
        if buffer[..read].iter().any(|b| *b != 0) {
            return Err(AppError::invalid("插件归档尾部含未声明内容"));
        }
    }
    // Between the end of the iteration and EOF, there must be at least one complete 512-byte block
    // containing only zeros. An archive that lacks such a block will result in an EOF at the end of
    // the iteration (due to the presence of trailing zero bytes). The fact that the last data
    // points to zeros does not constitute a valid format indication; therefore, simply assuming
    // that the last 1024 bytes are all zeros could lead to incorrect interpretations. Only when a
    // block containing only zeros, along with at least one more block containing zeros, is consumed
    // during the iteration, can it be considered equivalent to the originally specified 1024-byte
    // block.
    let tail_bytes = reader.consumed.saturating_sub(consumed_after_entries);
    if tail_bytes < 512
        || reader.consumed < 1024
        || reader.tail.len() != 1024
        || reader.tail.iter().any(|byte| *byte != 0)
    {
        return Err(AppError::invalid("插件归档结束块缺失"));
    }
    // EOF and rechecking before final success: The token may only be triggered during the
    // decompression/ending process. In such cases, even if the data is complete, it is necessary to
    // cancel the operation to prevent a race condition where a successful response is returned
    // after a cancel request has been sent.
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("插件安装已取消"));
    }
    // The evaluation is only considered reliable after all checks have been passed. If the evaluation fails, an error must be reported; the file cannot be allowed to proceed simply because it has been decompressed.
    if let Some(expected) = expected
        && (counted != expected.size
            || !kerminal_storage::encode_lower_hex(&hasher.finalize())
                .eq_ignore_ascii_case(&expected.sha256))
    {
        return Err(AppError::invalid("插件归档摘要或大小不匹配"));
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/plugin_install_archive.rs"]
mod tests;
