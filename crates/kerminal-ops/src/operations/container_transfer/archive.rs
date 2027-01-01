//! The container files are copied using streaming-based tar compression methods, along with limited decompression tools.
//!
//! @author kongweiguang

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

use kerminal_core::model::files::TransferKind;
use tar::{Archive, Builder, EntryType, Header};

/// Write each local file or directory into the tar archive one by one. Do not load the entire directory or file into memory at once.
pub(crate) fn build_local_archive(
    source: &Path,
    kind: TransferKind,
    archive_name: &str,
    writer: impl Write,
    mut on_file_bytes: impl FnMut(u64),
) -> io::Result<()> {
    validate_archive_name(archive_name)?;
    let metadata = fs::symlink_metadata(source)?;
    match (
        kind,
        metadata.file_type().is_file(),
        metadata.file_type().is_dir(),
    ) {
        (TransferKind::File, true, _) | (TransferKind::Directory, _, true) => {}
        (_, false, false) => return Err(invalid_data("传输源类型不受支持")),
        _ => return Err(invalid_data("传输源类型与请求不匹配")),
    }

    let mut builder = Builder::new(writer);
    append_source_entry(&mut builder, source, archive_name, &mut on_file_bytes)?;
    builder.finish()
}

/// Only unpacks the package within the empty directory that has been created exclusively by the caller. This ensures that any cleanup operations will not affect the paths used by other concurrent creators.
pub(crate) fn extract_local_archive_into_existing(
    reader: impl Read,
    staging_root: &Path,
    archive_name: &str,
    kind: TransferKind,
    mut on_file_bytes: impl FnMut(u64),
) -> io::Result<PathBuf> {
    validate_archive_name(archive_name)?;
    let staging_metadata = fs::symlink_metadata(staging_root)?;
    if staging_metadata.file_type().is_symlink() || !staging_metadata.is_dir() {
        return Err(invalid_data("staging 根必须是本次创建的普通目录"));
    }
    if fs::read_dir(staging_root)?.next().is_some() {
        return Err(invalid_data("staging 根必须为空"));
    }
    let object_root = staging_root.join(archive_name);
    let mut archive = Archive::new(reader);
    let entries = archive.entries()?;
    let mut root_prefix: Option<bool> = None;
    let mut seen = std::collections::HashSet::<PathBuf>::new();
    let mut file_entries = 0usize;

    for entry in entries {
        let mut entry = entry?;
        let archive_path = entry.path()?.into_owned();
        let components = safe_components(&archive_path)?;
        if components.is_empty() {
            return Err(invalid_data("tar 路径为空"));
        }
        let entry_type = entry.header().entry_type();
        let is_directory = entry_type.is_dir();
        let is_regular_file = entry_type.is_file() || entry_type == EntryType::Continuous;
        if !is_directory && !is_regular_file {
            return Err(invalid_data("tar 中包含不允许的链接或特殊文件"));
        }

        if root_prefix.is_none() {
            let starts_with_archive_root = components[0] == archive_name;
            root_prefix = Some(
                kind == TransferKind::Directory
                    && starts_with_archive_root
                    && (components.len() > 1 || is_directory),
            );
        }
        let relative_components = match (kind, root_prefix.unwrap_or(false)) {
            (TransferKind::Directory, true) => {
                if components[0] != archive_name {
                    return Err(invalid_data("tar 目录包含多个顶层对象"));
                }
                &components[1..]
            }
            (TransferKind::Directory, false) => components.as_slice(),
            (TransferKind::File, _) => {
                if !is_regular_file || components.len() != 1 {
                    return Err(invalid_data("tar 文件包含多个或嵌套对象"));
                }
                file_entries += 1;
                if file_entries > 1 {
                    return Err(invalid_data("tar 文件包含重复对象"));
                }
                &[]
            }
        };

        if kind == TransferKind::Directory && relative_components.is_empty() {
            if !is_directory {
                return Err(invalid_data("tar 目录根对象类型无效"));
            }
            continue;
        }
        let relative = relative_components
            .iter()
            .fold(PathBuf::new(), |mut path, component| {
                path.push(component);
                path
            });
        if !seen.insert(relative.clone()) {
            return Err(invalid_data("tar 中包含重复路径"));
        }
        let destination = if kind == TransferKind::File {
            object_root.clone()
        } else {
            object_root.join(&relative)
        };

        if is_directory {
            if kind == TransferKind::File {
                return Err(invalid_data("tar 文件目标不能是目录"));
            }
            ensure_safe_parent(staging_root, &destination)?;
            match fs::create_dir(&destination) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if !fs::symlink_metadata(&destination)?.file_type().is_dir() {
                        return Err(invalid_data("tar 路径已被非目录项占用"));
                    }
                }
                Err(error) => return Err(error),
            }
            set_safe_permissions(&destination, entry.header().mode().unwrap_or(0o755))?;
            continue;
        }

        if let Some(parent) = destination.parent() {
            create_safe_directories(staging_root, parent)?;
        }
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)?;
        let expected_size = entry.header().size()?;
        let copied = io::copy(
            &mut CountingReader::new(&mut entry, &mut on_file_bytes),
            &mut output,
        )?;
        if copied != expected_size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "tar 文件长度与 header 不一致",
            ));
        }
        output.flush()?;
        set_safe_permissions(&destination, entry.header().mode().unwrap_or(0o644))?;
    }

    if kind == TransferKind::File && file_entries != 1 {
        return Err(invalid_data("tar 文件缺少唯一文件对象"));
    }
    if kind == TransferKind::Directory {
        create_safe_directories(staging_root, &object_root)?;
    }
    Ok(object_root)
}

/// During recursive traversal, symbolic links and device nodes are ignored. Instead, each entry is listed in a stable order.
fn append_source_entry<W: Write>(
    builder: &mut Builder<W>,
    source: &Path,
    archive_path: &str,
    on_file_bytes: &mut impl FnMut(u64),
) -> io::Result<()> {
    validate_archive_path(archive_path)?;
    let metadata = fs::symlink_metadata(source)?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(invalid_data("目录传输暂不跟随或重建符号链接"));
    }
    if file_type.is_dir() {
        let mut header = tar_header(EntryType::Directory, 0, mode_for(&metadata));
        builder.append_data(&mut header, archive_path, io::empty())?;
        let mut children = fs::read_dir(source)?
            .map(|entry| entry.map(|entry| (entry.file_name(), entry.path())))
            .collect::<Result<Vec<_>, _>>()?;
        children.sort_by(|left, right| left.0.cmp(&right.0));
        for (name, child) in children {
            let name = name
                .to_str()
                .ok_or_else(|| invalid_data("传输路径包含不可编码的目录项"))?;
            if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
                return Err(invalid_data("传输路径包含无效目录项"));
            }
            let child_path = format!("{archive_path}/{name}");
            append_source_entry(builder, &child, &child_path, on_file_bytes)?;
        }
        return Ok(());
    }
    if !file_type.is_file() {
        return Err(invalid_data("目录传输不支持设备、管道或 socket"));
    }

    let mut file = File::open(source)?;
    let opened_metadata = file.metadata()?;
    if !opened_metadata.is_file() || opened_metadata.len() != metadata.len() {
        return Err(invalid_data("本地文件在打包期间发生变化"));
    }
    let mut header = tar_header(
        EntryType::Regular,
        opened_metadata.len(),
        mode_for(&opened_metadata),
    );
    builder.append_data(
        &mut header,
        archive_path,
        &mut CountingReader::new(&mut file, on_file_bytes),
    )
}

/// During the tar file reading and writing process, the progress is updated based on the content of each byte in the source file. The header of the archive is not considered part of the user’s file data.
struct CountingReader<'a, R, F> {
    inner: R,
    on_bytes: &'a mut F,
}

impl<'a, R, F> CountingReader<'a, R, F> {
    /// Pack individual archive files in a way that avoids reading the entire file before processing, thereby preventing additional memory usage.
    fn new(inner: R, on_bytes: &'a mut F) -> Self {
        Self { inner, on_bytes }
    }
}

impl<R, F> Read for CountingReader<'_, R, F>
where
    R: Read,
    F: FnMut(u64),
{
    /// Only reports the actual number of bytes after successful reading at the bottom level, ensuring that cancellations and short reads do not advance the interface progress prematurely.
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        if count > 0 {
            (self.on_bytes)(count as u64);
        }
        Ok(count)
    }
}

/// Fix the type, length, restricted permissions, and checksum of the GNU header, to avoid copying the host's ownership metadata.
fn tar_header(entry_type: EntryType, size: u64, mode: u32) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(entry_type);
    header.set_size(size);
    header.set_mode(mode & 0o777);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_cksum();
    header
}

/// The archive name must consist of a single UTF-8 encoded directory entry. This prevents the creation of absolute tar paths based on the source file names.
fn validate_archive_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', ':'])
        || name.chars().any(char::is_control)
    {
        return Err(invalid_data("传输对象名称无效"));
    }
    Ok(())
}

/// The tar entry only supports relative path components. Platform prefixes, root directories, and parent directory references are not allowed.
fn safe_components(path: &Path) -> io::Result<Vec<String>> {
    let mut components = Vec::new();
    for component in path.components() {
        let Component::Normal(value) = component else {
            return Err(invalid_data("tar 路径必须是相对普通路径"));
        };
        let value = value
            .to_str()
            .ok_or_else(|| invalid_data("tar 路径包含不可编码目录项"))?;
        if value.is_empty()
            || value.contains(['/', '\\', ':'])
            || value.chars().any(char::is_control)
        {
            return Err(invalid_data("tar 路径目录项无效"));
        }
        components.push(value.to_owned());
    }
    Ok(components)
}

/// Retain conventional read and write bits according to the host platform, and discard setuid, owner, and group information.
fn mode_for(metadata: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        if metadata.permissions().readonly() {
            0o444
        } else {
            0o644
        }
    }
}

/// Only the directories within the staging directory need to be recreated. It’s important to ensure that there are no symbolic links or other paths that might overwrite these directories.
fn create_safe_directories(root: &Path, target: &Path) -> io::Result<()> {
    let relative = target
        .strip_prefix(root)
        .map_err(|_| invalid_data("staging 路径越界"))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(invalid_data("staging 目录路径无效"));
        };
        current.push(name);
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let metadata = fs::symlink_metadata(&current)?;
                if !metadata.file_type().is_dir() {
                    return Err(invalid_data("staging 父路径不是普通目录"));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Confirm that the parent directory of the target to be written is located in the current staging root folder. This ensures that any changes to the path types during tar processing are not disrupted.
fn ensure_safe_parent(root: &Path, target: &Path) -> io::Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| invalid_data("staging 对象缺少父目录"))?;
    create_safe_directories(root, parent)
}

/// Only the regular permission bits from the archive are applied. When Windows cannot preserve the original permissions, the native ACLs will be used instead.
fn set_safe_permissions(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Verified that writing local relative paths to the POSIX tar namespace does not result in issues with the root directory or parent directory segments.
fn validate_archive_path(path: &str) -> io::Result<()> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains(['\\', ':'])
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || path.chars().any(char::is_control)
    {
        return Err(invalid_data("归档路径不是安全的相对路径"));
    }
    Ok(())
}

/// Using fixed error codes to indicate insecure archives is not safe. The specific path should not be displayed to upper-level users.
fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
