//! The OpenSSH configurations can be previewed before being imported, or they can be submitted through host management processes.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{
        SshConfigImportConflict, SshConfigImportEntry, SshConfigImportFailure, SshConfigImportJump,
        SshConfigImportPreview, SshConfigImportReport, SshConfigImportService,
        SshConfigImportSkipped,
        management::{
            HostAuthenticationMode, HostDraft, HostManagementService, HostRouteSettings,
            HostTerminalOptions, ManagedHost, ManagedJumpHost,
        },
    },
};
use kerminal_domain::{
    connections::{
        DEFAULT_SSH_KEEPALIVE_MS, HostEndpoint, RemoteProtocol, SshAuthentication, SshHostKeyPolicy,
    },
    identity::HostId,
};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_INCLUDE_DEPTH: usize = 4;
const MAX_FILES: usize = 256;
const MAX_STATEMENTS: usize = 16_384;
const MAX_HOST_PATTERNS: usize = 4_096;
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_JUMPS: usize = 8;

/// Maintains the compatibility of existing application-layer DTOs. At the same time, the infrastructure clearly indicates the host key policy and heartbeat interval requirements.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SshConfigImportCandidate {
    pub entry: SshConfigImportEntry,
    pub host_key_policy: SshHostKeyPolicy,
    pub keepalive_interval_ms: Option<u64>,
}

/// Conflicts involving policies still retain their original candidates. The caller cannot lose access to strict policies due to conflict resolution efforts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SshConfigImportPolicyConflict {
    pub candidate: SshConfigImportCandidate,
    pub reason: String,
}

/// The new API will return the policies along with the candidates. In contrast, the old API cannot handle cases where “Strict” mode must be explicitly skipped.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SshConfigImportPolicyPreview {
    pub candidates: Vec<SshConfigImportCandidate>,
    pub conflicts: Vec<SshConfigImportPolicyConflict>,
    pub skipped: Vec<SshConfigImportSkipped>,
}

/// The stateless adapter does not hold any user directories or private keys. Each preview operation reads the configuration snapshot specified by the caller.
pub struct FileSshConfigImportService;

#[async_trait]
impl SshConfigImportService for FileSshConfigImportService {
    /// File I/O operations are now handled by the blocking worker, preventing the calling executor from being blocked by disk read operations.
    async fn preview(
        &self,
        path: Option<&Path>,
        existing_hosts: &[ManagedHost],
    ) -> AppResult<SshConfigImportPreview> {
        preview_ssh_config_import(path, existing_hosts).await
    }

    /// All persistence is still managed through the application layer host management use case and revision gate.
    async fn import(
        &self,
        entries: Vec<SshConfigImportEntry>,
        hosts: &HostManagementService,
        group_id: Option<String>,
    ) -> AppResult<SshConfigImportReport> {
        import_ssh_config_entries(entries, hosts, group_id).await
    }
}

/// None. Uses the ~/.ssh/config file. Compared to the Include method, this approach always treats the ~/.ssh directory as the root directory, which is consistent with the OpenSSH user configuration settings.
pub async fn preview_ssh_config_import(
    path: Option<&Path>,
    existing_hosts: &[ManagedHost],
) -> AppResult<SshConfigImportPreview> {
    let ssh_directory = dirs::home_dir()
        .ok_or_else(|| AppError::not_found("无法确定用户主目录"))?
        .join(".ssh");
    let preview = preview_ssh_config_import_with_root(path, &ssh_directory, existing_hosts).await?;
    Ok(legacy_preview(preview))
}

/// It explicitly specifies that the include root directory should be returned as part of the policy. The entry configuration can be independently specified by the caller.
pub async fn preview_ssh_config_import_with_root(
    path: Option<&Path>,
    include_root: &Path,
    existing_hosts: &[ManagedHost],
) -> AppResult<SshConfigImportPolicyPreview> {
    let path = path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| include_root.join("config"));
    let include_root = include_root.to_path_buf();
    let existing = existing_hosts.to_vec();
    tokio::task::spawn_blocking(move || preview_blocking(&path, &include_root, &existing))
        .await
        .map_err(|error| AppError::infrastructure_with_source("SSH 配置解析任务失败", error))?
}

/// Since the DTO does not have a policy field, such candidates must be skipped. They cannot be returned through AutoTrust.
fn legacy_preview(preview: SshConfigImportPolicyPreview) -> SshConfigImportPreview {
    let mut result = SshConfigImportPreview {
        skipped: preview.skipped,
        ..Default::default()
    };
    for candidate in preview.candidates {
        if candidate.host_key_policy == SshHostKeyPolicy::Strict {
            result.skipped.push(SshConfigImportSkipped {
                name: candidate.entry.name,
                reason: "严格主机密钥策略需要使用带策略的导入接口".into(),
            });
        } else {
            result.candidates.push(candidate.entry);
        }
    }
    for conflict in preview.conflicts {
        if conflict.candidate.host_key_policy == SshHostKeyPolicy::Strict {
            result.skipped.push(SshConfigImportSkipped {
                name: conflict.candidate.entry.name,
                reason: "严格主机密钥策略需要使用带策略的导入接口".into(),
            });
        } else {
            result.conflicts.push(SshConfigImportConflict {
                entry: conflict.candidate.entry,
                reason: conflict.reason,
            });
        }
    }
    result
}

/// Specify a compatible preview for the root directory that is isolated, for use by older callers. However, strict policies will still be applied and the isolated directory will be skipped.
pub async fn preview_ssh_config_import_in_root(
    path: Option<&Path>,
    include_root: &Path,
    existing_hosts: &[ManagedHost],
) -> AppResult<SshConfigImportPreview> {
    Ok(legacy_preview(
        preview_ssh_config_import_with_root(path, include_root, existing_hosts).await?,
    ))
}

/// Read-back the directory item by item before importing, and assign stable IDs to them. If the result is unknown, stop immediately to avoid blind re-writing.
///
/// The `keepalive_interval_ms` identified during the preview phase is retained intact, including the corresponding `None` for `ServerAliveInterval 0`.
///
/// @author kongweiguang
pub async fn import_ssh_config_entries(
    entries: Vec<SshConfigImportEntry>,
    hosts: &HostManagementService,
    group_id: Option<String>,
) -> AppResult<SshConfigImportReport> {
    let entries = entries
        .into_iter()
        .map(|entry| {
            let keepalive_interval_ms = entry.keepalive_interval_ms;
            SshConfigImportCandidate {
                entry,
                host_key_policy: SshHostKeyPolicy::AutoTrust,
                keepalive_interval_ms,
            }
        })
        .collect();
    import_ssh_config_entries_with_policy(entries, hosts, group_id).await
}

/// The policy-based entry mechanism allows all host fields to be submitted at once. Strict policies are applied to candidate entries, and they are written back to the original host services after validation.
pub async fn import_ssh_config_entries_with_policy(
    entries: Vec<SshConfigImportCandidate>,
    hosts: &HostManagementService,
    group_id: Option<String>,
) -> AppResult<SshConfigImportReport> {
    let mut report = SshConfigImportReport::default();
    let mut entries = entries.into_iter();
    while let Some(candidate) = entries.next() {
        let SshConfigImportCandidate {
            entry,
            host_key_policy,
            keepalive_interval_ms,
        } = candidate;
        if let Err(error) = validate_import_entry(&entry) {
            report.failed.push(SshConfigImportFailure {
                name: entry.name,
                host_id: None,
                error,
            });
            continue;
        }
        let existing = match hosts.list_hosts().await {
            Ok(existing) => existing,
            Err(error) => {
                report.failed.push(SshConfigImportFailure {
                    name: entry.name,
                    host_id: None,
                    error,
                });
                report
                    .skipped
                    .extend(entries.map(|candidate| SshConfigImportSkipped {
                        name: candidate.entry.name,
                        reason: "主机目录不可读，未继续写入".into(),
                    }));
                break;
            }
        };
        if let Some(reason) = conflict_reason(&entry, &existing) {
            report.skipped.push(SshConfigImportSkipped {
                name: entry.name,
                reason,
            });
            continue;
        }
        let id = HostId::new();
        let name = entry.name.clone();
        match hosts
            .save_host(
                entry_to_draft(
                    entry,
                    id.clone(),
                    group_id.clone(),
                    host_key_policy,
                    keepalive_interval_ms,
                ),
                None,
            )
            .await
        {
            Ok(host) => report.imported.push(host),
            Err(error) => {
                let unknown = error.public_code() == PublicErrorCode::OutcomeUnknown;
                report.failed.push(SshConfigImportFailure {
                    name,
                    host_id: Some(id),
                    error,
                });
                if unknown {
                    report
                        .skipped
                        .extend(entries.map(|candidate| SshConfigImportSkipped {
                            name: candidate.entry.name,
                            reason: "前一项写入结果未知，须先按主机 ID 回读".into(),
                        }));
                    break;
                }
            }
        }
    }
    Ok(report)
}

/// The import process also verifies the entries submitted by the caller, ensuring that no routes that cannot be connected after editing or previewing are saved.
fn validate_import_entry(entry: &SshConfigImportEntry) -> AppResult<()> {
    if entry.name.trim().is_empty()
        || entry.name.chars().count() > 128
        || entry.name.chars().any(char::is_control)
        || entry.endpoint.validate().is_err()
        || entry.jump_hosts.len() > MAX_JUMPS
    {
        return Err(AppError::invalid("SSH 导入主机或跳板配置无效"));
    }
    let mut endpoints = vec![&entry.endpoint];
    for jump in &entry.jump_hosts {
        if jump.endpoint.validate().is_err()
            || endpoints
                .iter()
                .any(|existing| same_endpoint(existing, &jump.endpoint))
        {
            return Err(AppError::invalid("SSH 导入跳板地址无效或重复"));
        }
        endpoints.push(&jump.endpoint);
    }
    let paths = std::iter::once(entry.identity_file.as_ref()).chain(
        entry
            .jump_hosts
            .iter()
            .map(|jump| jump.identity_file.as_ref()),
    );
    if paths.flatten().any(|path| {
        path.to_str()
            .is_none_or(|value| value.trim().is_empty() || value.chars().any(char::is_control))
    }) {
        return Err(AppError::invalid("SSH 导入私钥路径无效"));
    }
    Ok(())
}

/// Map the path reference to an existing authentication model. The system agent is used by default; no credentials need to be created or copied.
fn authentication_for_path(
    path: Option<PathBuf>,
) -> (Option<SshAuthentication>, HostAuthenticationMode) {
    match path {
        Some(path) => (
            Some(SshAuthentication::PrivateKey {
                path: Some(path),
                secret: None,
                passphrase: None,
            }),
            HostAuthenticationMode::PrivateKey,
        ),
        None => (
            Some(SshAuthentication::Agent),
            HostAuthenticationMode::Agent,
        ),
    }
}

/// Create a complete draft in one go, avoiding the need to save the document and then manually add additional options or forwarding mechanisms later. This prevents the creation of semi-finished products.
///
/// @author kongweiguang
fn entry_to_draft(
    entry: SshConfigImportEntry,
    id: HostId,
    group_id: Option<String>,
    host_key_policy: SshHostKeyPolicy,
    keepalive_interval_ms: Option<u64>,
) -> HostDraft {
    let (authentication, authentication_mode) = authentication_for_path(entry.identity_file);
    let jump_hosts = entry
        .jump_hosts
        .into_iter()
        .map(|jump| {
            let (authentication, authentication_mode) = authentication_for_path(jump.identity_file);
            ManagedJumpHost {
                name: jump.endpoint.host.clone(),
                endpoint: jump.endpoint,
                authentication,
                authentication_mode,
            }
        })
        .collect();
    HostDraft {
        id: Some(id),
        group_id,
        name: entry.name,
        note: None,
        protocol: RemoteProtocol::Ssh,
        endpoint: entry.endpoint,
        authentication,
        authentication_mode,
        rdp_password: None,
        route: HostRouteSettings {
            proxy: None,
            jump_hosts,
        },
        serial: None,
        tags: Vec::new(),
        sort_order: 0,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms,
        terminal_options: HostTerminalOptions {
            forward_agent: entry.forward_agent,
            host_key_policy,
            ..Default::default()
        },
        sftp_options: Default::default(),
        rdp_display: Default::default(),
    }
}

/// It’s important to avoid using the username as a identifier for different network endpoints, so that the same host:port cannot be imported more than once.
fn same_endpoint(left: &HostEndpoint, right: &HostEndpoint) -> bool {
    left.port == right.port && left.host.eq_ignore_ascii_case(&right.host)
}

/// Any conflicts with existing names or network endpoints will not be automatically resolved.
fn conflict_reason(entry: &SshConfigImportEntry, existing: &[ManagedHost]) -> Option<String> {
    let normalized_name = entry.name.to_lowercase();
    if existing
        .iter()
        .any(|host| host.name.to_lowercase() == normalized_name)
    {
        Some("已有同名主机".into())
    } else if existing
        .iter()
        .any(|host| same_endpoint(&host.endpoint, &entry.endpoint))
    {
        Some("已有相同 SSH 网络端点".into())
    } else {
        None
    }
}

#[derive(Clone)]
enum Statement {
    Host(Vec<String>),
    Option(String, Vec<String>),
    Include(Vec<Statement>),
    Match,
}

#[derive(Default)]
struct Loader {
    aliases: Vec<String>,
    skipped: Vec<SshConfigImportSkipped>,
    files: usize,
    total_bytes: usize,
    statements: usize,
    include_root: Option<PathBuf>,
}

impl Loader {
    /// The first time the “Include” operation is performed, a fixed root directory is established. Subsequent recursive operations cannot expand the scope of the directory, as this is determined by whether the root directory is a symbolic link or not.
    fn include_root(&mut self, base: &Path) -> AppResult<PathBuf> {
        if let Some(root) = &self.include_root {
            return Ok(root.clone());
        }
        let root = fs::canonicalize(base).map_err(|error| {
            AppError::infrastructure_with_source("SSH Include 根目录无法读取", error)
        })?;
        self.include_root = Some(root.clone());
        Ok(root)
    }
}

/// Construct an ordered statement tree, then evaluate each alias one by one. Keep track of the positions of elements with the “Include” attribute and the conditions related to hosts.
fn preview_blocking(
    path: &Path,
    include_root: &Path,
    existing: &[ManagedHost],
) -> AppResult<SshConfigImportPolicyPreview> {
    let mut loader = Loader::default();
    let statements = load_file(path, include_root, 0, &mut Vec::new(), &mut loader)?;
    let mut preview = SshConfigImportPolicyPreview {
        skipped: loader.skipped,
        ..Default::default()
    };
    let mut seen_names = HashSet::new();
    for alias in loader.aliases {
        if !seen_names.insert(alias.to_ascii_lowercase()) {
            continue;
        }
        let mut discovery = Evaluated::default();
        evaluate(&statements, &alias, &mut true, &mut discovery);
        if !discovery.discovered {
            preview.skipped.push(SshConfigImportSkipped {
                name: alias,
                reason: "此别名所在的 Include 条件对它不生效".into(),
            });
            continue;
        }
        let entry = match resolve_entry(&alias, &statements) {
            Ok(entry) => entry,
            Err(reason) => {
                preview.skipped.push(SshConfigImportSkipped {
                    name: alias,
                    reason,
                });
                continue;
            }
        };
        let conflict = conflict_reason(&entry.entry, existing).or_else(|| {
            preview
                .candidates
                .iter()
                .find(|other| same_endpoint(&entry.entry.endpoint, &other.entry.endpoint))
                .map(|_| "与本次预览中的其他主机具有相同网络端点".to_owned())
        });
        if let Some(reason) = conflict {
            preview.conflicts.push(SshConfigImportPolicyConflict {
                candidate: entry,
                reason,
            });
        } else {
            preview.candidates.push(entry);
        }
    }
    Ok(preview)
}

/// It is also necessary to verify the opened handles to prevent the path from being replaced with symbolic links to the root directory after normalization.
fn open_ssh_config_file(path: &Path, include_root: Option<&Path>) -> AppResult<File> {
    let file = File::open(path)
        .map_err(|error| AppError::infrastructure_with_source("SSH 配置文件无法读取", error))?;
    if let Some(root) = include_root {
        let actual = opened_config_path(&file)?;
        if !actual.starts_with(root) {
            return Err(AppError::invalid(
                "SSH Include 打开的文件超出允许的配置根目录",
            ));
        }
    }
    Ok(file)
}

/// Linux reads the kernel parsing results from the already opened descriptors, thereby avoiding the need to follow any potentially replaceable paths again.
#[cfg(target_os = "linux")]
fn opened_config_path(file: &File) -> AppResult<PathBuf> {
    use std::os::fd::AsRawFd;
    fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).map_err(|error| {
        AppError::infrastructure_with_source("SSH Include 句柄路径无法读取", error)
    })
}

/// In macOS, the opened handle is directly queried, and it is not possible to normalize the returned path again or introduce a path replacement window.
#[cfg(target_os = "macos")]
fn opened_config_path(file: &File) -> AppResult<PathBuf> {
    use std::{
        ffi::CStr,
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
    };
    let mut buffer = [0u8; libc::PATH_MAX as usize];
    // SECURITY: File descriptors are valid. The FGETPATH function writes data into buffers of size PATH_MAX, and these buffers remain active during the call.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) } < 0 {
        return Err(AppError::infrastructure_with_source(
            "SSH Include 句柄路径无法读取",
            std::io::Error::last_os_error(),
        ));
    }
    let bytes = CStr::from_bytes_until_nul(&buffer)
        .map_err(|_| AppError::invalid("SSH Include 句柄路径无效"))?
        .to_bytes();
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

/// Windows retrieves the final path from the opened file handle, ensuring that the reparameterization process does not bypass boundaries.
#[cfg(windows)]
fn opened_config_path(file: &File) -> AppResult<PathBuf> {
    use std::{
        os::windows::{ffi::OsStringExt, io::AsRawHandle},
        ptr,
    };
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    // SAFETY: The file handle remains active during the call; when the length is zero, the system only returns the required number of characters.
    let needed = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), ptr::null_mut(), 0, 0) };
    if needed == 0 {
        return Err(AppError::infrastructure_with_source(
            "SSH Include 句柄路径无法读取",
            std::io::Error::last_os_error(),
        ));
    }
    let capacity = needed
        .checked_add(1)
        .ok_or_else(|| AppError::invalid("SSH Include 句柄路径过长"))?;
    let mut buffer = vec![0u16; capacity as usize];
    // SAFETY: The handle is valid, the buffer is writable, and its capacity matches the number of characters passed in.
    let written = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle(), buffer.as_mut_ptr(), capacity, 0)
    };
    if written == 0 || written >= capacity {
        return Err(AppError::infrastructure_with_source(
            "SSH Include 句柄路径无法读取",
            std::io::Error::last_os_error(),
        ));
    }
    buffer.truncate(written as usize);
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&buffer)))
}

/// Platforms that do not support handle path queries should remain rejected, to avoid mistaking the path string as a security boundary.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn opened_config_path(_: &File) -> AppResult<PathBuf> {
    Err(AppError::unsupported(
        "当前平台无法校验 SSH Include 文件句柄",
    ))
}

/// After opening the file, the actual number of bytes read is limited; the current recursion stack is normalized to detect symbolic links and circular paths in relative paths.
fn load_file(
    path: &Path,
    base: &Path,
    depth: usize,
    stack: &mut Vec<PathBuf>,
    loader: &mut Loader,
) -> AppResult<Vec<Statement>> {
    if depth > MAX_INCLUDE_DEPTH || loader.files >= MAX_FILES {
        return Err(AppError::invalid("SSH Include 嵌套深度或文件数量超过上限"));
    }
    let canonical = fs::canonicalize(path)
        .map_err(|error| AppError::infrastructure_with_source("SSH 配置文件无法打开", error))?;
    let include_root = if depth > 0 {
        let root = loader.include_root(base)?;
        if !canonical.starts_with(&root) {
            return Err(AppError::invalid("SSH Include 超出允许的配置根目录"));
        }
        Some(root)
    } else {
        None
    };
    if stack.contains(&canonical) {
        return Err(AppError::invalid("SSH Include 存在循环引用"));
    }
    loader.files += 1;
    let file = open_ssh_config_file(&canonical, include_root.as_deref())?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| AppError::infrastructure_with_source("SSH 配置文件读取失败", error))?;
    if bytes.len() > MAX_FILE_BYTES as usize
        || loader.total_bytes.saturating_add(bytes.len()) > MAX_TOTAL_BYTES
    {
        return Err(AppError::invalid("SSH 配置文件大小超过上限"));
    }
    loader.total_bytes += bytes.len();
    let content = std::str::from_utf8(&bytes)
        .map_err(|error| AppError::infrastructure_with_source("SSH 配置文件编码无效", error))?;
    stack.push(canonical);
    let mut result = Vec::new();
    for line in content.lines() {
        let mut words =
            tokenize(line).map_err(|_| AppError::invalid("SSH 配置包含无效引号或转义"))?;
        if words.is_empty() {
            continue;
        }
        loader.statements += 1;
        if loader.statements > MAX_STATEMENTS {
            return Err(AppError::invalid("SSH 配置指令数量超过上限"));
        }
        let keyword = words.remove(0).to_ascii_lowercase();
        match keyword.as_str() {
            "host" => {
                if words.is_empty() {
                    return Err(AppError::invalid("SSH Host 缺少模式"));
                }
                for pattern in &words {
                    if loader.aliases.len() + loader.skipped.len() >= MAX_HOST_PATTERNS {
                        return Err(AppError::invalid("SSH Host 模式数量超过上限"));
                    }
                    if pattern.contains(['*', '?', '!']) {
                        loader.skipped.push(SshConfigImportSkipped {
                            name: pattern.clone(),
                            reason: "通配符或否定模式不作为独立主机导入".into(),
                        });
                    } else {
                        loader.aliases.push(pattern.clone());
                    }
                }
                result.push(Statement::Host(words));
            }
            "include" => {
                if words.is_empty() {
                    return Err(AppError::invalid("SSH Include 缺少路径"));
                }
                for word in words {
                    let root = loader.include_root(base)?;
                    for included in expand_include(&word, base, &root)? {
                        result.push(Statement::Include(load_file(
                            &included,
                            base,
                            depth + 1,
                            stack,
                            loader,
                        )?));
                    }
                }
            }
            "match" => result.push(Statement::Match),
            _ => result.push(Statement::Option(keyword, words)),
        }
    }
    stack.pop();
    Ok(result)
}

/// Only the configuration parameters are split; the backslashes in the normal Windows paths remain intact, and neither shell operations nor environment variable expansion is performed.
fn tokenize(line: &str) -> Result<Vec<String>, ()> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut started = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek().is_some_and(|next| {
                next.is_whitespace() || matches!(next, '\\' | '"' | '\'' | '#')
            }) =>
            {
                if let Some(next) = chars.next() {
                    word.push(next);
                    started = true;
                }
            }
            '"' | '\'' if quote == Some(ch) => {
                quote = None;
                started = true;
            }
            '"' | '\'' if quote.is_none() => {
                quote = Some(ch);
                started = true;
            }
            '#' if quote.is_none() => break,
            '=' if quote.is_none() && words.len() <= 1 && !started => {}
            '=' if quote.is_none() && words.is_empty() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            ch if ch.is_whitespace() && quote.is_none() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            _ => {
                word.push(ch);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err(());
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

/// Process each level in a standardized manner. Only read the directories after including the path, to avoid wildcard characters, parent directories, and symbolic links from escaping the allowed root structure.
fn expand_include(value: &str, base: &Path, root: &Path) -> AppResult<Vec<PathBuf>> {
    if value.contains(['[', ']']) {
        return Err(AppError::unsupported(
            "SSH Include 字符类模式暂不支持，无法保证预览完整",
        ));
    }
    let base = if base.is_absolute() {
        base.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| {
                AppError::infrastructure_with_source("SSH Include 根目录无法解析", error)
            })?
            .join(base)
    };
    let base = normalize_include_path(&base)?;
    let input = expand_home(value).map_err(|_| AppError::invalid("SSH Include 主目录无法展开"))?;
    let path = normalize_include_path(&if input.is_absolute() {
        input
    } else {
        base.join(input)
    })?;
    let relative = path
        .strip_prefix(&base)
        .map_err(|_| AppError::invalid("SSH Include 超出允许的配置根目录"))?;
    let mut paths = vec![root.to_path_buf()];
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return Err(AppError::invalid("SSH Include 路径无效"));
        };
        let pattern = part.to_string_lossy();
        let mut matches = Vec::new();
        for parent in &paths {
            if pattern.contains(['*', '?']) {
                let entries = match fs::read_dir(parent) {
                    Ok(entries) => entries,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(AppError::infrastructure_with_source(
                            "SSH Include 目录读取失败",
                            error,
                        ));
                    }
                };
                for entry in entries {
                    let entry = entry.map_err(|error| {
                        AppError::infrastructure_with_source("SSH Include 目录读取失败", error)
                    })?;
                    if wildcard_match_case(
                        &pattern,
                        &entry.file_name().to_string_lossy(),
                        cfg!(windows),
                    ) && let Some(path) = canonical_include(&entry.path(), root)?
                    {
                        matches.push(path);
                        if matches.len() > MAX_FILES {
                            return Err(AppError::invalid("SSH Include 匹配文件数量超过上限"));
                        }
                    }
                }
            } else if let Some(path) = canonical_include(&parent.join(part), root)? {
                matches.push(path);
            }
        }
        matches.sort();
        paths = matches;
    }
    Ok(paths)
}

/// First, simplify the parent components. Then perform lexical boundary checks. Do not access any paths that go beyond the allowed boundaries provided by the user.
fn normalize_include_path(path: &Path) -> AppResult<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(AppError::invalid("SSH Include 路径超出允许根目录"));
                }
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    if !normalized.is_absolute() {
        return Err(AppError::invalid("SSH Include 路径必须是绝对路径"));
    }
    Ok(normalized)
}

/// All existing components are verified based on their actual paths. Ordinary includes that do not exist are ignored according to OpenSSH semantics.
fn canonical_include(path: &Path, root: &Path) -> AppResult<Option<PathBuf>> {
    let canonical = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(AppError::infrastructure_with_source(
                "SSH Include 路径无法读取",
                error,
            ));
        }
    };
    if !canonical.starts_with(root) {
        return Err(AppError::invalid(
            "SSH Include 符号链接超出允许的配置根目录",
        ));
    }
    Ok(Some(canonical))
}

/// The path only expands to the ~/ directory of the current user; it does not read the contents of the IdentityFile file.
fn expand_home(value: &str) -> Result<PathBuf, ()> {
    if value == "~" {
        return dirs::home_dir().ok_or(());
    }
    if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return dirs::home_dir().map(|home| home.join(rest)).ok_or(());
    }
    if value.starts_with('~') {
        return Err(());
    }
    Ok(PathBuf::from(value))
}

/// In host mode, ASCII letters are treated as case-insensitive. The include path is matched according to the case sensitivity of the specific platform.
fn wildcard_match(pattern: &str, value: &str) -> bool {
    wildcard_match_case(pattern, value, true)
}

/// Use bounded backtracking to handle the distinction between * and?. Do not confuse the path comparison rules for different platforms with each other.
fn wildcard_match_case(pattern: &str, value: &str, ignore_case: bool) -> bool {
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let (mut p, mut v, mut star, mut mark) = (0, 0, None, 0);
    while v < value.len() {
        if p < pattern.len()
            && (pattern[p] == b'?'
                || if ignore_case {
                    pattern[p].eq_ignore_ascii_case(&value[v])
                } else {
                    pattern[p] == value[v]
                })
        {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            mark = v;
        } else if let Some(index) = star {
            mark += 1;
            v = mark;
            p = index + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

/// In the multi-mode mode, at least one positive match is required. Any negative matches will be excluded from consideration.
fn host_matches(patterns: &[String], alias: &str) -> bool {
    let mut matched = false;
    for pattern in patterns {
        if let Some(negative) = pattern.strip_prefix('!') {
            if wildcard_match(negative, alias) {
                return false;
            }
        } else if wildcard_match(pattern, alias) {
            matched = true;
        }
    }
    matched
}

#[derive(Default)]
struct Evaluated {
    values: HashMap<String, String>,
    identities: Vec<String>,
    unsupported: Option<String>,
    discovered: bool,
}

/// Each field uses the default value specified in OpenSSH; the “Include” option is only applied when the conditions for the current host are met.
fn evaluate(statements: &[Statement], alias: &str, active: &mut bool, values: &mut Evaluated) {
    for statement in statements {
        match statement {
            Statement::Host(patterns) => {
                *active = host_matches(patterns, alias);
                if *active
                    && patterns.iter().any(|pattern| {
                        !pattern.contains(['*', '?', '!']) && pattern.eq_ignore_ascii_case(alias)
                    })
                {
                    values.discovered = true;
                }
            }
            Statement::Include(included) if *active => {
                // After the Include response is received, OpenSSH restores the matching status of the outer Host element.
                let mut included_active = *active;
                evaluate(included, alias, &mut included_active, values);
            }
            Statement::Match => {
                values.unsupported = Some("含有无法安全求值的 Match 条件".into());
                *active = false;
            }
            Statement::Option(key, args) if *active => {
                if key == "identityfile" {
                    if args.len() == 1 {
                        values.identities.push(args[0].clone());
                    } else {
                        values.unsupported = Some("IdentityFile 参数无效".into());
                    }
                } else if matches!(key.as_str(), "proxyjump" | "proxycommand") {
                    // OpenSSH treats both types of proxies as equivalent, with the first one encountered determining the routing method to use.
                    if !values.values.contains_key("proxyjump")
                        && !values.values.contains_key("proxycommand")
                    {
                        if key == "proxycommand" && !args.is_empty() {
                            values.values.insert(key.clone(), args.join(" "));
                        } else if args.len() == 1 {
                            values.values.insert(key.clone(), args[0].clone());
                        } else {
                            values.unsupported = Some(format!("{} 参数无效", key));
                        }
                    }
                } else if matches!(
                    key.as_str(),
                    "hostname"
                        | "user"
                        | "port"
                        | "forwardagent"
                        | "stricthostkeychecking"
                        | "serveraliveinterval"
                ) {
                    if args.len() != 1 {
                        values.unsupported = Some(format!("{} 参数无效", key));
                    } else {
                        values
                            .values
                            .entry(key.clone())
                            .or_insert_with(|| args[0].clone());
                    }
                }
            }
            _ => {}
        }
    }
}

/// A single target has predictable projection properties. The jump server will use the same configuration for evaluation, rather than relying on guessed alias addresses.
struct Resolved {
    endpoint: HostEndpoint,
    identity: Option<PathBuf>,
    proxy_jump: Option<String>,
    forward_agent: bool,
    host_key_policy: SshHostKeyPolicy,
    keepalive_interval_ms: Option<u64>,
}

/// Unsupported tokens, multiple private keys, and ProxyCommand options will be explicitly skipped, to ensure that the preview matches the actual SSH behavior.
///
/// The jump server does not carry a separate keepalive field. Therefore, when `for_jump` is true,
/// the jump server will not be mistakenly skipped simply because its own `ServerAliveInterval`
/// exceeds the 600-second limit for the target host.
///
/// @author kongweiguang
fn resolve(
    alias: &str,
    statements: &[Statement],
    explicit_user: Option<&str>,
    for_jump: bool,
) -> Result<Resolved, String> {
    let mut values = Evaluated::default();
    evaluate(statements, alias, &mut true, &mut values);
    if let Some(reason) = values.unsupported {
        return Err(reason);
    }
    if values
        .values
        .get("proxycommand")
        .is_some_and(|value| !value.eq_ignore_ascii_case("none"))
    {
        return Err("ProxyCommand 无法转换为跳板配置".into());
    }
    let hostname = values
        .values
        .get("hostname")
        .map(String::as_str)
        .unwrap_or(alias)
        .replace("%h", alias);
    if hostname.contains('%') {
        return Err("HostName 含未支持的 token".into());
    }
    let username = explicit_user
        .map(str::to_owned)
        .or_else(|| values.values.get("user").cloned())
        .or_else(|| std::env::var("USER").ok())
        .or_else(|| std::env::var("USERNAME").ok())
        .ok_or("无法确定 SSH 默认用户名")?;
    let port = match values.values.get("port") {
        Some(port) => port
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or("SSH 端口无效")?,
        None => 22,
    };
    let forward_agent = match values
        .values
        .get("forwardagent")
        .map(|value| value.to_ascii_lowercase())
    {
        Some(value) if value == "yes" => true,
        Some(value) if value == "no" => false,
        Some(_) => return Err("ForwardAgent 仅支持 yes 或 no".into()),
        None => false,
    };
    let host_key_policy = match values
        .values
        .get("stricthostkeychecking")
        .map(|value| value.to_ascii_lowercase())
    {
        Some(value) if value == "yes" => SshHostKeyPolicy::Strict,
        Some(value) if value == "no" || value == "off" => SshHostKeyPolicy::AutoTrust,
        Some(_) => return Err("StrictHostKeyChecking 策略无法无损导入".into()),
        None => SshHostKeyPolicy::AutoTrust,
    };
    let keepalive_interval_ms = if for_jump {
        None
    } else {
        match values.values.get("serveraliveinterval") {
            Some(raw) => {
                let seconds = raw
                    .parse::<u16>()
                    .ok()
                    .filter(|seconds| *seconds <= 600)
                    .ok_or("ServerAliveInterval 必须为 0 到 600 秒")?;
                (seconds != 0).then_some(u64::from(seconds) * 1000)
            }
            None => Some(DEFAULT_SSH_KEEPALIVE_MS),
        }
    };
    let identities: Vec<_> = values
        .identities
        .iter()
        .filter(|identity| !identity.eq_ignore_ascii_case("none"))
        .collect();
    if identities.len() > 1 {
        return Err("多个 IdentityFile 无法安全映射到单个私钥路径".into());
    }
    let identity = match identities.first() {
        Some(path) if path.contains('%') => return Err("IdentityFile 含未支持的 token".into()),
        Some(path) => Some(expand_home(path).map_err(|_| "IdentityFile 主目录无法展开")?),
        None => None,
    };
    let endpoint = HostEndpoint {
        host: hostname,
        port,
        username,
    };
    endpoint
        .validate()
        .map_err(|_| "SSH 主机地址或用户名无效")?;
    Ok(Resolved {
        endpoint,
        identity,
        proxy_jump: values.values.get("proxyjump").cloned(),
        forward_agent,
        host_key_policy,
        keepalive_interval_ms,
    })
}

#[cfg(test)]
#[path = "../../tests/unit/ssh_config_import_relative.rs"]
mod relative_include_tests;

/// ProxyJump supports explicit user identification, port specification, IPv6 address notation, and multi-hop configurations. It also adheres to the authentication settings defined for each alias.
fn resolve_entry(
    alias: &str,
    statements: &[Statement],
) -> Result<SshConfigImportCandidate, String> {
    let target = resolve(alias, statements, None, false)?;
    let mut jumps = Vec::new();
    if let Some(proxy) = target
        .proxy_jump
        .as_deref()
        .filter(|value| !value.eq_ignore_ascii_case("none"))
    {
        for item in proxy.split(',') {
            if jumps.len() >= MAX_JUMPS {
                return Err("ProxyJump 超过支持的跳板数量".into());
            }
            let (user, host, port) = parse_jump(item)?;
            let mut jump = resolve(host, statements, user, true)?;
            if jump.host_key_policy != target.host_key_policy {
                return Err("跳板与目标的主机密钥策略不同，无法无损导入".into());
            }
            if jump
                .proxy_jump
                .as_deref()
                .is_some_and(|value| !value.eq_ignore_ascii_case("none"))
            {
                return Err("嵌套 ProxyJump 无法安全展开".into());
            }
            if let Some(port) = port {
                jump.endpoint.port = port;
            }
            jump.endpoint.validate().map_err(|_| "ProxyJump 端点无效")?;
            if same_endpoint(&jump.endpoint, &target.endpoint)
                || jumps.iter().any(|prior: &SshConfigImportJump| {
                    same_endpoint(&prior.endpoint, &jump.endpoint)
                })
            {
                return Err("ProxyJump 包含重复或循环端点".into());
            }
            jumps.push(SshConfigImportJump {
                endpoint: jump.endpoint,
                identity_file: jump.identity,
            });
        }
    }
    Ok(SshConfigImportCandidate {
        host_key_policy: target.host_key_policy,
        keepalive_interval_ms: target.keepalive_interval_ms,
        entry: SshConfigImportEntry {
            name: alias.to_owned(),
            endpoint: target.endpoint,
            identity_file: target.identity,
            jump_hosts: jumps,
            forward_agent: target.forward_agent,
            keepalive_interval_ms: target.keepalive_interval_ms,
        },
    })
}

/// Only those gateway protocols that can be losslessly mapped to the endpoint are accepted. URIs containing passwords or ambiguous structures will be rejected.
fn parse_jump(value: &str) -> Result<(Option<&str>, &str, Option<u16>), String> {
    if value.is_empty() || value.contains("//") {
        return Err("ProxyJump 格式无效".into());
    }
    let (user, host_port) = match value.rsplit_once('@') {
        Some((user, host)) if !user.is_empty() && !user.contains('@') => (Some(user), host),
        Some(_) => return Err("ProxyJump 用户名无效".into()),
        None => (None, value),
    };
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        let (host, suffix) = rest.split_once(']').ok_or("ProxyJump IPv6 格式无效")?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':').ok_or("ProxyJump 端口无效")?)
        };
        (host, port)
    } else if let Some((host, port)) = host_port.split_once(':') {
        if port.contains(':') {
            return Err("ProxyJump IPv6 地址必须使用方括号".into());
        }
        (host, Some(port))
    } else {
        (host_port, None)
    };
    if host.is_empty() {
        return Err("ProxyJump 主机名为空".into());
    }
    let port = match port {
        Some(port) => Some(
            port.parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or("ProxyJump 端口无效")?,
        ),
        None => None,
    };
    Ok((user, host, port))
}
