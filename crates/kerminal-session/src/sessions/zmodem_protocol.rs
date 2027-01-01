//! ZMODEM handshake mechanism, interface-less protocol state machine, and local file boundaries.
//!
//! @author kongweiguang

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use tempfile::NamedTempFile;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use zmodem2::{Action, Event, FileInfo, Position, Receiver, Sender};

use kerminal_application::sessions::ZmodemDirection;
use kerminal_storage::storage::{AtomicCommitError, CommitMode, commit_staged_file};

/// Similar to the `canit` function of lrzsz, the caller must send the request completely and wait for the other party to complete their actions before proceeding.
pub(crate) const CANCEL_SEQUENCE: [u8; 20] = [
    0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08,
    0x08, 0x08, 0x08, 0x08,
];

/// The first frame is separated from the subsequent data, ensuring that it can be processed in order after the ownership is changed.
#[derive(Debug)]
pub(crate) struct Handshake {
    pub direction: ZmodemDirection,
    pub frame: Vec<u8>,
}

/// For each detection, both the regular text and the byte order after handshake are retained.
#[derive(Debug, Default)]
pub(crate) struct Detection {
    pub visible: Vec<u8>,
    pub handshake: Option<Handshake>,
    pub remaining: Vec<u8>,
}

/// Only the prefixes that may be used in the ZHEX handshake process are stored temporarily, to prevent any unnecessary retention of output from regular terminals.
#[derive(Default)]
pub(crate) struct HandshakeDetector {
    pending: Vec<u8>,
}

impl HandshakeDetector {
    /// Recognize the correct initial frame based on the CRC value for each byte. Ensure that no bytes are lost during multi-block reads.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Detection {
        let mut result = Detection::default();
        for (index, &byte) in bytes.iter().enumerate() {
            self.pending.push(byte);
            loop {
                if let Some(direction) = is_initial_header(&self.pending) {
                    result.handshake = Some(Handshake {
                        direction,
                        frame: std::mem::take(&mut self.pending),
                    });
                    result.remaining.extend_from_slice(&bytes[index + 1..]);
                    return result;
                }
                if is_possible_initial_header(&self.pending) {
                    break;
                }
                result.visible.push(self.pending.remove(0));
                if self.pending.is_empty() {
                    break;
                }
            }
        }
        result
    }

    /// When the session is closed or the prefix waiting time exceeds the limit, the cache will be returned to avoid the permanent disappearance of normal output.
    pub(crate) fn flush(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }

    /// When the `unresolved` prefix is present, the `reader` will initiate a limited timeout period to prevent ordinary asterisks from remaining visible for too long.
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
}

/// Only standard ZHEX initial frame prefixes are allowed. This reduces the delay in normal outputs and minimizes misjudgments.
fn is_possible_initial_header(bytes: &[u8]) -> bool {
    const PREFIX: &[u8] = b"**\x18B0";
    if bytes.len() <= PREFIX.len() {
        return PREFIX.starts_with(bytes);
    }
    if !bytes.starts_with(PREFIX) || bytes.len() > 18 || !matches!(bytes[5], b'0' | b'1') {
        return false;
    }
    bytes[6..].iter().all(u8::is_ascii_hexdigit)
}

/// Verify the integrity of the entire frame and the CRC checksum, to avoid initiating file transfer based solely on text strings that may be present in the terminal.
fn is_initial_header(bytes: &[u8]) -> Option<ZmodemDirection> {
    if bytes.len() != 18 || !is_possible_initial_header(bytes) {
        return None;
    }
    let mut decoded = [0_u8; 7];
    for (offset, pair) in bytes[4..].as_chunks::<2>().0.iter().enumerate() {
        let hi = (pair[0] as char).to_digit(16)? as u8;
        let lo = (pair[1] as char).to_digit(16)? as u8;
        decoded[offset] = (hi << 4) | lo;
    }
    let mut crc = 0_u16;
    for byte in &decoded {
        crc ^= u16::from(*byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    if crc != 0 {
        return None;
    }
    match decoded[0] {
        0 => Some(ZmodemDirection::Download),
        1 => Some(ZmodemDirection::Upload),
        _ => None,
    }
}

/// Only those remote control frames that have been consumed by the sender’s state machine are considered. Cross-block reading allows for the identification of legitimate ZSKIPs.
#[derive(Default)]
struct HeaderScanner {
    candidate: Vec<u8>,
}

impl HeaderScanner {
    /// The receiver side only processes control frames. Only after receiving a CRC confirmation will the system correct the event where the upstream party skipped some messages.
    fn push(&mut self, bytes: &[u8]) -> bool {
        let mut skipped = false;
        for byte in bytes {
            self.candidate.push(*byte);
            loop {
                match parse_header(&self.candidate) {
                    HeaderParse::Pending => break,
                    HeaderParse::Valid(frame) => {
                        skipped |= frame == 5;
                        self.candidate.clear();
                        break;
                    }
                    HeaderParse::Invalid => {
                        self.candidate.remove(0);
                        if self.candidate.is_empty() {
                            break;
                        }
                    }
                }
            }
        }
        skipped
    }
}

enum HeaderParse {
    Pending,
    Invalid,
    Valid(u8),
}

/// Identify ZHEX, ZBIN, and ZBIN32, including ZDLE escape sequences. No skipping is allowed in cases of malformed data or verification failures.
fn parse_header(bytes: &[u8]) -> HeaderParse {
    const HEX_START: &[u8] = b"**\x18B";
    const BIN_START: &[u8] = b"*\x18A";
    const BIN32_START: &[u8] = b"*\x18C";
    if [HEX_START, BIN_START, BIN32_START]
        .iter()
        .any(|prefix| prefix.starts_with(bytes))
    {
        return HeaderParse::Pending;
    }
    if bytes.starts_with(HEX_START) {
        if bytes.len() < 18 {
            return if bytes[4..].iter().all(u8::is_ascii_hexdigit) {
                HeaderParse::Pending
            } else {
                HeaderParse::Invalid
            };
        }
        if bytes.len() != 18 {
            return HeaderParse::Invalid;
        }
        let mut decoded = [0_u8; 7];
        for (index, pair) in bytes[4..].as_chunks::<2>().0.iter().enumerate() {
            let Some(high) = (pair[0] as char).to_digit(16) else {
                return HeaderParse::Invalid;
            };
            let Some(low) = (pair[1] as char).to_digit(16) else {
                return HeaderParse::Invalid;
            };
            decoded[index] = ((high << 4) | low) as u8;
        }
        return if crc16(&decoded) == 0 {
            HeaderParse::Valid(decoded[0])
        } else {
            HeaderParse::Invalid
        };
    }
    let is_crc32 = if bytes.starts_with(BIN_START) {
        false
    } else if bytes.starts_with(BIN32_START) {
        true
    } else {
        return HeaderParse::Invalid;
    };
    let expected = if is_crc32 { 9 } else { 7 };
    let mut decoded = Vec::with_capacity(expected);
    let mut index = 3;
    while index < bytes.len() && decoded.len() < expected {
        let byte = bytes[index];
        index += 1;
        if byte == 0x18 {
            if index == bytes.len() {
                return HeaderParse::Pending;
            }
            let escaped = bytes[index];
            index += 1;
            decoded.push(match escaped {
                b'l' => 0x7f,
                b'm' => 0xff,
                _ if escaped & 0x60 == 0x40 => escaped ^ 0x40,
                _ => return HeaderParse::Invalid,
            });
        } else {
            decoded.push(byte);
        }
    }
    if decoded.len() < expected {
        return HeaderParse::Pending;
    }
    if index != bytes.len() {
        return HeaderParse::Invalid;
    }
    let valid = if is_crc32 {
        crc32(&decoded[..5]).to_le_bytes() == decoded[5..9]
    } else {
        crc16(&decoded) == 0
    };
    if valid {
        HeaderParse::Valid(decoded[0])
    } else {
        HeaderParse::Invalid
    }
}

/// ZMODEM's 16-bit frame verification mechanism utilizes CRC-16/XMODEM algorithm. The initial value of this checksum is zero.
fn crc16(bytes: &[u8]) -> u16 {
    let mut crc = 0_u16;
    for byte in bytes {
        crc ^= u16::from(*byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// ZBIN32 uses CRC-32/ISO-HDLC algorithm. Only those frames with correct checksums are considered valid and generate control events.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Copy the short buffer borrowed from the library, allowing the caller to execute operations asynchronously without holding a copy of the state machine.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ProtocolAction {
    WriteWire(Vec<u8>),
    ReadFile { offset: u32, max_len: usize },
    WriteFile(Vec<u8>),
    FileStarted { name: Vec<u8>, size: Option<u32> },
    FileCompleted,
    FileSkipped,
    SessionCompleted,
    Aborted,
    Idle,
}

/// Protocol errors are retained as source issues; errors in path validation and local submission are not disguised as successful operations from the remote side.
#[derive(Debug, Error)]
pub(crate) enum TransferError {
    #[error("ZMODEM 协议错误: {0}")]
    Protocol(#[from] zmodem2::Error),
    #[error("本地文件错误: {0}")]
    Io(#[from] io::Error),
    #[error("文件名不安全或不受支持")]
    InvalidName,
    #[error("文件超过 ZMODEM 文件大小限制")]
    FileTooLarge,
    #[error("当前协议方向不支持此操作")]
    InvalidDirection,
    #[error("本地提交结果未知: {0}")]
    CommitUnknown(io::Error),
    #[error("文件操作已取消")]
    Cancelled,
}

enum ProtocolInner {
    Upload(Sender),
    Download(Receiver),
}

/// Each SSH session has only one protocol instance, and the tasks belonging to the reader are processed in serial.
pub(crate) struct ZmodemProtocol {
    inner: ProtocolInner,
    pending_wire: Option<Vec<u8>>,
    wire_offset: usize,
    incoming_headers: HeaderScanner,
    skipped_file: bool,
}

impl ZmodemProtocol {
    /// Download and receive the files manually. First, check the local path before responding from the remote side.
    pub(crate) fn new(direction: ZmodemDirection) -> Result<Self, TransferError> {
        let inner = match direction {
            ZmodemDirection::Upload => ProtocolInner::Upload(Sender::new()?),
            ZmodemDirection::Download => {
                let mut receiver = Receiver::new()?;
                receiver.set_manual_file_accept(true);
                ProtocolInner::Download(receiver)
            }
        };
        Ok(Self {
            inner,
            pending_wire: None,
            wire_offset: 0,
            incoming_headers: HeaderScanner::default(),
            skipped_file: false,
        })
    }

    /// Return the actual consumed length. Any remaining inputs must be retried or returned to the terminal during subsequent polls.
    pub(crate) fn feed_wire(&mut self, bytes: &[u8]) -> Result<usize, TransferError> {
        let consumed = match &mut self.inner {
            ProtocolInner::Upload(sender) => sender.submit_wire(bytes)?,
            ProtocolInner::Download(receiver) => receiver.submit_wire(bytes)?,
        };
        if matches!(self.inner, ProtocolInner::Upload(_))
            && self.incoming_headers.push(&bytes[..consumed])
        {
            self.skipped_file = true;
        }
        Ok(consumed)
    }

    /// First, handle the output actions. Then, allow the caller to obtain more input data. This ensures compliance with the protocol’s requirements regarding backpressure.
    pub(crate) fn poll(&mut self) -> ProtocolAction {
        if let Some(pending) = &self.pending_wire {
            return ProtocolAction::WriteWire(pending[self.wire_offset..].to_vec());
        }
        let download = matches!(self.inner, ProtocolInner::Download(_));
        let action = match &mut self.inner {
            ProtocolInner::Upload(sender) => sender.poll(),
            ProtocolInner::Download(receiver) => receiver.poll(),
        };
        match action {
            Action::WriteWire(bytes) => {
                let mut wire = bytes.to_vec();
                if download {
                    enable_escaped_control_characters(&mut wire);
                }
                self.pending_wire = Some(wire.clone());
                self.wire_offset = 0;
                ProtocolAction::WriteWire(wire)
            }
            Action::ReadFile { offset, max_len } => ProtocolAction::ReadFile {
                offset: offset.get(),
                max_len,
            },
            Action::WriteFile(bytes) => ProtocolAction::WriteFile(bytes.to_vec()),
            Action::Event(Event::FileStarted(info)) => ProtocolAction::FileStarted {
                name: info.name.to_vec(),
                size: info.size.map(Position::get),
            },
            Action::Event(Event::FileCompleted) => {
                if std::mem::take(&mut self.skipped_file) {
                    ProtocolAction::FileSkipped
                } else {
                    ProtocolAction::FileCompleted
                }
            }
            Action::Event(Event::SessionCompleted) => ProtocolAction::SessionCompleted,
            Action::Event(Event::Aborted) => ProtocolAction::Aborted,
            _ => ProtocolAction::Idle,
        }
    }

    /// Only those bytes that are actually written to the transport layer are considered valid. Any missing bytes will be filled in during the next poll operation.
    pub(crate) fn wire_written(&mut self, count: usize) {
        let accepted = self
            .pending_wire
            .as_ref()
            .map_or(0, |pending| count.min(pending.len() - self.wire_offset));
        match &mut self.inner {
            ProtocolInner::Upload(sender) => sender.wire_written(accepted),
            ProtocolInner::Download(receiver) => receiver.wire_written(accepted),
        }
        self.wire_offset += accepted;
        if self
            .pending_wire
            .as_ref()
            .is_some_and(|pending| self.wire_offset == pending.len())
        {
            self.pending_wire = None;
            self.wire_offset = 0;
        }
    }

    /// Only names and lengths that have been verified through local file checks are used during the upload process.
    pub(crate) fn start_file(&mut self, name: &[u8], size: u32) -> Result<(), TransferError> {
        match &mut self.inner {
            ProtocolInner::Upload(sender) => {
                Ok(sender.start_file(FileInfo::new(name, Some(Position::new(size))))?)
            }
            _ => Err(TransferError::InvalidDirection),
        }
    }

    /// Notified that the current batch has been completed. The protocol will now be used to terminate the process.
    pub(crate) fn finish(&mut self) -> Result<(), TransferError> {
        match &mut self.inner {
            ProtocolInner::Upload(sender) => Ok(sender.finish()?),
            _ => Err(TransferError::InvalidDirection),
        }
    }

    /// Feeds the file chunk at the requested offset back to the state machine without buffering the whole file.
    pub(crate) fn submit_file(&mut self, data: &[u8]) -> Result<(), TransferError> {
        match &mut self.inner {
            ProtocolInner::Upload(sender) => Ok(sender.submit_file(data)?),
            _ => Err(TransferError::InvalidDirection),
        }
    }

    /// Only after the local storage is successful can the data be confirmed. This prevents any disk failures from being considered as a successful completion of the process.
    pub(crate) fn file_written(&mut self, count: usize) -> Result<(), TransferError> {
        match &mut self.inner {
            ProtocolInner::Download(receiver) => Ok(receiver.file_written(count)?),
            _ => Err(TransferError::InvalidDirection),
        }
    }

    /// Files are received from scratch. The first version of the files that are not restored cannot be considered reliable.
    pub(crate) fn accept_file(&mut self) -> Result<(), TransferError> {
        match &mut self.inner {
            ProtocolInner::Download(receiver) => Ok(receiver.accept_file_at(0)?),
            _ => Err(TransferError::InvalidDirection),
        }
    }

    /// Hand the timeout over to the protocol state machine, and the caller is responsible for the final bounded waiting.
    pub(crate) fn timeout(&mut self) -> Result<(), TransferError> {
        match &mut self.inner {
            ProtocolInner::Upload(sender) => Ok(sender.timeout()?),
            ProtocolInner::Download(receiver) => Ok(receiver.timeout()?),
        }
    }
}

/// There is no ESCCTL configuration in the upstream side. All that needs to be done is to modify the correct ZRINIT frames and recalculate the checksums. It is required that the peer side supports the conversion of control characters.
fn enable_escaped_control_characters(wire: &mut [u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    if wire.len() < 18 {
        return;
    }
    for start in 0..=wire.len() - 18 {
        let frame = &mut wire[start..start + 18];
        if is_initial_header(frame) != Some(ZmodemDirection::Upload) {
            continue;
        }
        let mut decoded = [0_u8; 5];
        for (index, pair) in frame[4..14].as_chunks::<2>().0.iter().enumerate() {
            let Some(high) = (pair[0] as char).to_digit(16) else {
                return;
            };
            let Some(low) = (pair[1] as char).to_digit(16) else {
                return;
            };
            decoded[index] = ((high << 4) | low) as u8;
        }
        decoded[4] |= 0x40;
        let mut crc = 0_u16;
        for byte in decoded {
            crc ^= u16::from(byte) << 8;
            for _ in 0..8 {
                crc = if crc & 0x8000 != 0 {
                    (crc << 1) ^ 0x1021
                } else {
                    crc << 1
                };
            }
        }
        let replacement = [decoded[4], (crc >> 8) as u8, crc as u8];
        for (index, byte) in replacement.into_iter().enumerate() {
            frame[12 + index * 2] = HEX[usize::from(byte >> 4)];
            frame[13 + index * 2] = HEX[usize::from(byte & 0x0f)];
        }
    }
}

/// Files that are uploaded are always associated with already opened ordinary files, thereby avoiding the need to re-parse user paths for each file.
pub(crate) struct UploadFile {
    file: File,
    pub name: Vec<u8>,
    pub size: u32,
}

impl UploadFile {
    /// Reject directories and files that exceed the allowed limit, to prevent protocol offsets from being truncated.
    pub(crate) fn open(path: &Path) -> Result<Self, TransferError> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(TransferError::InvalidName);
        }
        let size = u32::try_from(metadata.len()).map_err(|_| TransferError::FileTooLarge)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(TransferError::InvalidName)?;
        validate_name(name)?;
        Ok(Self {
            file,
            name: name.as_bytes().to_vec(),
            size,
        })
    }

    /// The response protocol specifies an offset for data reading, and limits the amount of data that can be loaded into memory. This helps prevent large files from occupying all of the memory resources.
    pub(crate) fn read(&mut self, offset: u32, max_len: usize) -> Result<Vec<u8>, TransferError> {
        self.file.seek(SeekFrom::Start(u64::from(offset)))?;
        let mut bytes = vec![0; max_len.min(1024 * 1024)];
        let count = self.file.read(&mut bytes)?;
        bytes.truncate(count);
        Ok(bytes)
    }
}

/// The downloaded files are stored in the specified directory. Drop will automatically clean up any incomplete files.
pub(crate) struct DownloadFile {
    temp: NamedTempFile,
    directory: PathBuf,
    name: String,
}

impl DownloadFile {
    /// Only single-layer UTF-8 file names are allowed. The target directory must be specified by the user.
    pub(crate) fn create(directory: &Path, name: &[u8]) -> Result<Self, TransferError> {
        let name = std::str::from_utf8(name).map_err(|_| TransferError::InvalidName)?;
        validate_name(name)?;
        if !fs::metadata(directory)?.is_dir() {
            return Err(TransferError::InvalidName);
        }
        let temp = NamedTempFile::new_in(directory)?;
        Ok(Self {
            temp,
            directory: directory.to_path_buf(),
            name: name.to_owned(),
        })
    }

    /// After the data is written to the temporary file, it must be confirmed by the caller before being used as protocol data. The temporary file will not directly overwrite the target file.
    pub(crate) fn write(&mut self, bytes: &[u8]) -> Result<(), TransferError> {
        self.temp.write_all(bytes)?;
        Ok(())
    }

    /// Atoms are submitted without any coverage restrictions; if multiple entities with the same name are created simultaneously, the system will try the next available name.
    pub(crate) fn commit(
        mut self,
        cancellation: &CancellationToken,
    ) -> Result<PathBuf, TransferError> {
        self.temp.flush()?;
        self.temp.as_file().sync_all()?;
        for index in 0..10_000 {
            if cancellation.is_cancelled() {
                return Err(TransferError::Cancelled);
            }
            let candidate = if index == 0 {
                self.name.clone()
            } else {
                numbered_name(&self.name, index)
            };
            let destination = self.directory.join(candidate);
            match commit_staged_file(
                self.temp.path(),
                &destination,
                CommitMode::MoveStagedNoReplace,
            ) {
                Ok(()) => return Ok(destination),
                Err(AtomicCommitError::NotCommitted(error))
                    if error.kind() == io::ErrorKind::AlreadyExists =>
                {
                    continue;
                }
                Err(AtomicCommitError::NotCommitted(error)) => return Err(error.into()),
                Err(AtomicCommitError::CommitUnknown(error)) => {
                    return Err(TransferError::CommitUnknown(error));
                }
            }
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "同名文件过多").into())
    }
}

/// Cross-platform rejection paths, device names, and names that are standardized according to Windows conventions can change their meaning.
fn validate_name(name: &str) -> Result<(), TransferError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.ends_with(['.', ' '])
        || name.chars().any(|character| {
            character.is_control()
                || matches!(
                    character,
                    '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
                )
        })
        || !matches!(
            Path::new(name).components().next(),
            Some(Component::Normal(_))
        )
    {
        return Err(TransferError::InvalidName);
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return Err(TransferError::InvalidName);
    }
    Ok(())
}

/// A serial number is added before the extension name, making it easier for users to identify the automatically created copies.
fn numbered_name(name: &str, index: usize) -> String {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => format!("{stem} ({index}).{extension}"),
        _ => format!("{name} ({index})"),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/zmodem_protocol.rs"]
mod tests;
