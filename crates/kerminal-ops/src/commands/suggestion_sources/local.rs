//! Bounded local directory, PATH and Git suggestions, never executing user input or reading shell history files.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    path::{Component, Path, PathBuf, Prefix},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use kerminal_application::{AppError, AppResult, commands::CommandSuggestionProvider};
use kerminal_domain::commands::{
    CommandHistoryTarget, CommandSuggestionActivation, CommandSuggestionCandidate,
    CommandSuggestionReplacementRange, CommandSuggestionRequest, CommandSuggestionSensitivity,
    SuggestionProviderKind,
};
use tokio::{io::AsyncReadExt, process::Command, sync::Mutex};
use tokio_util::sync::CancellationToken;

use super::{
    prefix_score, requested,
    syntax::{self, ParsedPrefix, ShellFamily},
};

const DIRECTORY_TTL: Duration = Duration::from_secs(2);
const COMMAND_TTL: Duration = Duration::from_secs(20);
const MAX_DIRECTORY_ENTRIES: usize = 4_096;
const MAX_CACHE_DIRECTORIES: usize = 32;
const MAX_PATH_DIRECTORIES: usize = 64;
const MAX_CANDIDATES: usize = 100;

#[derive(Clone)]
struct LocalEntry {
    name: String,
    directory: bool,
    executable: bool,
}

type CachedEntries = (Instant, Arc<Vec<LocalEntry>>);

/// Local sources only cache bounded directory projections; Git's existing single source is routed per target by the remote adapter.
#[derive(Default)]
pub struct LocalCommandSuggestionProvider {
    directories: Mutex<HashMap<PathBuf, CachedEntries>>,
    commands: Mutex<Option<(Instant, Arc<Vec<String>>)>>,
}

impl LocalCommandSuggestionProvider {
    /// Construction touches neither disk nor user config; real directories are only read in queries with explicit local context.
    pub fn new() -> Self {
        Self::default()
    }

    /// The cache only holds directory projections with bounded count and lifetime; missing directories count as no match, other IO errors stay visible.
    async fn directory_entries(
        &self,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> AppResult<Arc<Vec<LocalEntry>>> {
        if let Some((created, entries)) = self.directories.lock().await.get(path)
            && created.elapsed() < DIRECTORY_TTL
        {
            return Ok(Arc::clone(entries));
        }
        let mut directory = tokio::select! {
            _ = cancellation.cancelled() => return Err(AppError::cancelled("本地路径建议已取消")),
            result = tokio::fs::read_dir(path) => match result {
                Ok(directory) => directory,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Arc::new(Vec::new())),
                Err(error) => return Err(AppError::infrastructure_with_source("读取本地建议目录失败", error)),
            }
        };
        let mut entries = Vec::new();
        let mut complete = true;
        loop {
            let entry = tokio::select! {
                _ = cancellation.cancelled() => return Err(AppError::cancelled("本地路径建议已取消")),
                result = directory.next_entry() => result.map_err(|error| AppError::infrastructure_with_source("读取本地建议目录失败", error))?,
            };
            let Some(entry) = entry else { break };
            if entries.len() >= MAX_DIRECTORY_ENTRIES {
                complete = false;
                break;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.chars().any(char::is_control) {
                continue;
            }
            let metadata = tokio::select! {
                _ = cancellation.cancelled() => return Err(AppError::cancelled("本地路径建议已取消")),
                result = entry.metadata() => match result { Ok(value) => value, Err(_) => continue },
            };
            entries.push(LocalEntry {
                executable: is_executable(&name, &metadata),
                directory: metadata.is_dir(),
                name,
            });
        }
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        let entries = Arc::new(entries);
        if complete {
            let mut cache = self.directories.lock().await;
            if cache.len() >= MAX_CACHE_DIRECTORIES
                && !cache.contains_key(path)
                && let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, (created, _))| *created)
                    .map(|(key, _)| key.clone())
            {
                cache.remove(&oldest);
            }
            cache.insert(path.to_owned(), (Instant::now(), Arc::clone(&entries)));
        }
        Ok(entries)
    }

    /// Only enumerate the single directory level the cursor points at; relative paths must be based on a confirmed live cwd.
    async fn paths(
        &self,
        request: &CommandSuggestionRequest,
        prefix: &ParsedPrefix,
        cancellation: &CancellationToken,
    ) -> AppResult<Vec<CommandSuggestionCandidate>> {
        let path_context = prefix.token.value.contains(['/', '\\'])
            || syntax::command_name(prefix).is_some_and(syntax::accepts_bare_path);
        if !path_context {
            return Ok(Vec::new());
        }
        let (parent, typed) = split_path(&prefix.token.value);
        let Some(directory) = resolve_directory(parent, request.cwd.as_deref()) else {
            return Ok(Vec::new());
        };
        let entries = self.directory_entries(&directory, cancellation).await?;
        let separator = if cfg!(windows) && parent.contains('\\') {
            '\\'
        } else if parent.contains('/')
            || matches!(prefix.shell, ShellFamily::Posix | ShellFamily::Fish)
        {
            '/'
        } else {
            std::path::MAIN_SEPARATOR
        };
        let mut candidates = Vec::new();
        #[cfg(windows)]
        let mut case_insensitive = None;
        #[cfg(windows)]
        let mut case_probes = 0usize;
        for entry in entries.iter() {
            if entry.name.starts_with('.') && !typed.starts_with('.') {
                continue;
            }
            let suffix = if let Some(suffix) = entry.name.strip_prefix(typed) {
                suffix
            } else {
                #[cfg(not(windows))]
                {
                    continue;
                }
                #[cfg(windows)]
                {
                    let Some(suffix) = case_variant_suffix(&entry.name, typed) else {
                        continue;
                    };
                    let insensitive = match case_insensitive {
                        Some(value) => value,
                        None => {
                            let value =
                                directory_is_case_insensitive(&directory, cancellation).await?;
                            case_insensitive = Some(value);
                            value
                        }
                    };
                    if !insensitive || case_probes >= MAX_CANDIDATES {
                        continue;
                    }
                    case_probes += 1;
                    let original = directory.join(&entry.name);
                    let variant = directory.join(format!("{typed}{suffix}"));
                    if !same_windows_entry(original, variant, cancellation).await? {
                        continue;
                    }
                    suffix
                }
            };
            let mut display = format!("{parent}{}", entry.name);
            let mut completed = format!("{parent}{typed}{suffix}");
            if entry.directory {
                display.push(separator);
                completed.push(separator);
            }
            let Some(replacement) =
                syntax::append_literal(&request.input, request.cursor, prefix, &completed)
            else {
                continue;
            };
            candidates.push(local_candidate(
                request,
                prefix,
                SuggestionProviderKind::LocalPath,
                &display,
                replacement,
                if entry.directory {
                    "本地目录"
                } else {
                    "本地文件"
                },
                prefix_score(typed, &entry.name, entry.directory),
            ));
            if candidates.len() >= MAX_CANDIDATES {
                break;
            }
        }
        Ok(candidates)
    }

    /// The PATH source only reads the machine environment inherited by the app, never executing a shell or guessing user profile dynamic changes.
    async fn commands(
        &self,
        request: &CommandSuggestionRequest,
        prefix: &ParsedPrefix,
        cancellation: &CancellationToken,
    ) -> AppResult<Vec<CommandSuggestionCandidate>> {
        if !syntax::is_command_position(prefix)
            || prefix.token.value.is_empty()
            || prefix.token.value.contains(['/', '\\'])
        {
            return Ok(Vec::new());
        }
        let cached = self
            .commands
            .lock()
            .await
            .clone()
            .filter(|(created, _)| created.elapsed() < COMMAND_TTL);
        let names = if let Some((_, names)) = cached {
            names
        } else {
            let mut names = HashSet::new();
            let mut complete = true;
            let path = std::env::var_os("PATH").unwrap_or_default();
            for directory in std::env::split_paths(&path)
                .filter(|path| path.is_absolute())
                .take(MAX_PATH_DIRECTORIES)
            {
                if cancellation.is_cancelled() {
                    return Err(AppError::cancelled("本地命令建议已取消"));
                }
                if is_network_or_device_path(&directory) {
                    complete = false;
                    continue;
                }
                match self.directory_entries(&directory, cancellation).await {
                    Ok(entries) => names.extend(
                        entries
                            .iter()
                            .filter(|entry| entry.executable && !entry.directory)
                            .map(|entry| entry.name.clone()),
                    ),
                    Err(error) if cancellation.is_cancelled() => return Err(error),
                    Err(_) => complete = false,
                }
            }
            let mut names = names.into_iter().collect::<Vec<_>>();
            names.sort();
            names.truncate(8_192);
            let names = Arc::new(names);
            if complete {
                *self.commands.lock().await = Some((Instant::now(), Arc::clone(&names)));
            }
            names
        };
        Ok(names
            .iter()
            .filter(|name| name.starts_with(&prefix.token.value))
            .filter_map(|name| {
                let replacement =
                    syntax::append_literal(&request.input, request.cursor, prefix, name)?;
                Some(local_candidate(
                    request,
                    prefix,
                    SuggestionProviderKind::LocalCommand,
                    name,
                    replacement,
                    "本机 PATH 命令",
                    prefix_score(&prefix.token.value, name, false) - 0.1,
                ))
            })
            .take(MAX_CANDIDATES)
            .collect())
    }
}

#[async_trait::async_trait]
impl CommandSuggestionProvider for LocalCommandSuggestionProvider {
    /// Local paths and commands have independent states; Git keeps its existing single source identifier.
    fn supported_providers(&self) -> Vec<SuggestionProviderKind> {
        vec![
            SuggestionProviderKind::LocalPath,
            SuggestionProviderKind::LocalCommand,
        ]
    }

    /// Local files and inherited PATH cannot be used for SSH, serial or other targets.
    fn supports_provider_target(
        &self,
        provider: SuggestionProviderKind,
        target: CommandHistoryTarget,
    ) -> bool {
        target == CommandHistoryTarget::Local
            && matches!(
                provider,
                SuggestionProviderKind::LocalPath | SuggestionProviderKind::LocalCommand
            )
    }

    /// No local IO is triggered when the cursor is not at line end or shell syntax cannot be reliably parsed.
    async fn suggest(
        &self,
        request: CommandSuggestionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<CommandSuggestionCandidate>> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("本地建议查询已取消"));
        }
        if request.target != CommandHistoryTarget::Local
            || request.cursor != request.input.chars().count()
            || request.input.len() > 32_000
            || request.input.chars().any(char::is_control)
        {
            return Ok(Vec::new());
        }
        let Some(prefix) = syntax::parse_prefix(
            &request.input,
            request.cursor,
            syntax::named_shell_family(request.shell.as_deref()),
        ) else {
            return Ok(Vec::new());
        };
        let mut candidates = Vec::new();
        if requested(&request, SuggestionProviderKind::LocalPath) {
            candidates.extend(self.paths(&request, &prefix, &cancellation).await?);
        }
        if requested(&request, SuggestionProviderKind::LocalCommand) {
            candidates.extend(self.commands(&request, &prefix, &cancellation).await?);
        }
        Ok(candidates)
    }
}

/// Local Git only executes fixed read-only argv; no user input is injected, and child processes are killed on cancellation.
pub(super) async fn git_suggestions(
    request: &CommandSuggestionRequest,
    cancellation: CancellationToken,
) -> AppResult<Vec<CommandSuggestionCandidate>> {
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("本地 Git 建议已取消"));
    }
    if !requested(request, SuggestionProviderKind::Git)
        || request.cursor != request.input.chars().count()
        || request.input.len() > 32_000
        || request.input.chars().any(char::is_control)
    {
        return Ok(Vec::new());
    }
    let Some(cwd) = request.cwd.as_deref().filter(|cwd| {
        Path::new(cwd).is_absolute()
            && !is_network_or_device_path(Path::new(cwd))
            && !cwd.chars().any(char::is_control)
    }) else {
        return Ok(Vec::new());
    };
    let Some(prefix) = syntax::parse_prefix(
        &request.input,
        request.cursor,
        syntax::named_shell_family(request.shell.as_deref()),
    ) else {
        return Ok(Vec::new());
    };
    let words = prefix
        .preceding_words
        .iter()
        .map(|word| word.value.as_str())
        .collect::<Vec<_>>();
    if words.first().copied() != Some("git") {
        return Ok(Vec::new());
    }
    let choices = if words.len() == 1 {
        [
            "add", "branch", "checkout", "clone", "commit", "diff", "fetch", "log", "merge",
            "pull", "push", "rebase", "restore", "status", "switch", "tag",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
    } else if words.len() == 2
        && matches!(
            words[1],
            "branch"
                | "checkout"
                | "diff"
                | "log"
                | "merge"
                | "rebase"
                | "restore"
                | "show"
                | "switch"
                | "tag"
        )
        && !prefix.token.value.starts_with('-')
    {
        read_git_refs(cwd, &cancellation).await?
    } else {
        Vec::new()
    };
    Ok(choices
        .into_iter()
        .filter(|name| name.starts_with(&prefix.token.value) && !name.starts_with('-'))
        .filter_map(|name| {
            let replacement =
                syntax::append_literal(&request.input, request.cursor, &prefix, &name)?;
            Some(local_candidate(
                request,
                &prefix,
                SuggestionProviderKind::Git,
                &name,
                replacement,
                "本地 Git",
                prefix_score(&prefix.token.value, &name, false) - 0.05,
            ))
        })
        .take(MAX_CANDIDATES)
        .collect())
}

/// Git child processes inherit no repository-redirectable variables, never prompt for authentication, and are bounded in runtime and read count.
/// Windows uses windowless processes, so background auto-suggestions never interrupt the current desktop.
async fn read_git_refs(cwd: &str, cancellation: &CancellationToken) -> AppResult<Vec<String>> {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .args([
            "-c",
            "core.fsmonitor=false",
            "for-each-ref",
            "--count=500",
            "--format=%(refname:short)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(AppError::infrastructure_with_source(
                "启动本地 Git 建议失败",
                error,
            ));
        }
    };
    let operation = async {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AppError::infrastructure("本地 Git 输出不可用"))?;
        let mut bytes = Vec::new();
        stdout
            .take(256 * 1024 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| {
                AppError::infrastructure_with_source("读取本地 Git 引用失败", error)
            })?;
        if bytes.len() > 256 * 1024 {
            return Err(AppError::invalid("本地 Git 引用输出超过限制"));
        }
        let status = child.wait().await.map_err(|error| {
            AppError::infrastructure_with_source("等待本地 Git 完成失败", error)
        })?;
        Ok::<_, AppError>((status, bytes))
    };
    let outcome = tokio::select! {
        _ = cancellation.cancelled() => Err(AppError::cancelled("本地 Git 建议已取消")),
        result = tokio::time::timeout(Duration::from_secs(2), operation) => match result {
            Ok(result) => result,
            Err(_) => Err(AppError::timeout("本地 Git 建议超时")),
        }
    };
    let (status, stdout) = match outcome {
        Ok(output) => output,
        Err(error) => {
            stop_git_process(&mut child).await?;
            return Err(error);
        }
    };
    if !status.success() {
        return Ok(Vec::new());
    }
    let text =
        std::str::from_utf8(&stdout).map_err(|_| AppError::invalid("本地 Git 引用编码无效"))?;
    let mut refs = text
        .lines()
        .filter(|line| !line.is_empty() && !line.chars().any(char::is_control))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    refs.sort();
    refs.dedup();
    Ok(refs)
}

/// On error, kill first and wait finitely for the child; when reclamation cannot be confirmed, never treat it as finished.
async fn stop_git_process(child: &mut tokio::process::Child) -> AppResult<()> {
    let _ = child.start_kill();
    match tokio::time::timeout(Duration::from_millis(750), child.wait()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(AppError::infrastructure_with_source(
            "等待本地 Git 子进程退出失败",
            error,
        )),
        Err(_) => Err(AppError::outcome_unknown("本地 Git 子进程未能在期限内回收")),
    }
}

/// Separate the path prefix actually typed by the user; Unix allows backslash as an ordinary file-name character.
fn split_path(value: &str) -> (&str, &str) {
    let separator = if cfg!(windows) {
        value.rfind(['/', '\\'])
    } else {
        value.rfind('/')
    };
    match separator {
        Some(index) => (&value[..=index], &value[index + 1..]),
        None => ("", value),
    }
}

/// Compare case variants at Unicode scalar boundaries; final file names must still be confirmed by the real file system.
#[cfg(windows)]
fn case_variant_suffix<'a>(name: &'a str, typed: &str) -> Option<&'a str> {
    let mut positions = name.char_indices();
    for _ in typed.chars() {
        positions.next()?;
    }
    let end = positions.next().map_or(name.len(), |(index, _)| index);
    (name[..end].to_uppercase() == typed.to_uppercase()).then_some(&name[end..])
}

/// Directory case-sensitivity queries use a blocking worker; when unconfirmable, strict case matching is kept.
#[cfg(windows)]
async fn directory_is_case_insensitive(
    path: &Path,
    cancellation: &CancellationToken,
) -> AppResult<bool> {
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("本地路径建议已取消"));
    }
    let path = path.to_owned();
    tokio::select! {
        _ = cancellation.cancelled() => Err(AppError::cancelled("本地路径建议已取消")),
        result = tokio::task::spawn_blocking(move || windows_directory_is_case_insensitive(&path)) => {
            result.map_err(|source| AppError::infrastructure_with_source("查询本地目录大小写属性失败", source))
        }
    }
}

/// Only when the system confirms the directory flag is zero are case variants attempted; unknown flags or system errors conservatively degrade.
#[cfg(windows)]
fn windows_directory_is_case_insensitive(path: &Path) -> bool {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_CASE_SENSITIVE_INFO, FILE_FLAG_BACKUP_SEMANTICS, FileCaseSensitiveInfo,
        GetFileInformationByHandleEx,
    };

    let Ok(directory) = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
    else {
        return false;
    };
    let mut info = FILE_CASE_SENSITIVE_INFO::default();
    // SAFETY: the directory handle stays valid during the call, and info points to a writable struct of correct size.
    let success = unsafe {
        GetFileInformationByHandleEx(
            directory.as_raw_handle(),
            FileCaseSensitiveInfo,
            (&mut info as *mut FILE_CASE_SENSITIVE_INFO).cast(),
            std::mem::size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
        )
    };
    success != 0 && info.Flags == 0
}

/// Case variants must point to the same file identity as the original directory entry, so different objects or unconfirmable paths are never selected.
#[cfg(windows)]
async fn same_windows_entry(
    original: PathBuf,
    variant: PathBuf,
    cancellation: &CancellationToken,
) -> AppResult<bool> {
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("本地路径建议已取消"));
    }
    tokio::select! {
        _ = cancellation.cancelled() => Err(AppError::cancelled("本地路径建议已取消")),
        result = tokio::task::spawn_blocking(move || {
            match (windows_file_identity(&original), windows_file_identity(&variant)) {
                (Some(original), Some(variant)) => original == variant,
                _ => false,
            }
        }) => result.map_err(|source| AppError::infrastructure_with_source("核对本地路径身份失败", source)),
    }
}

/// Use the 128-bit identity given by the file system rather than names or timestamps; never guess when no reliable identity is available.
#[cfg(windows)]
fn windows_file_identity(path: &Path) -> Option<(u64, [u8; 16])> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
    };

    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the file handle stays valid during the call, and info is a writable FILE_ID_INFO of sufficient size.
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if success == 0 || info.FileId.Identifier.iter().all(|byte| *byte == 0) {
        return None;
    }
    Some((info.VolumeSerialNumber, info.FileId.Identifier))
}

/// Reject unknown cwd, network and device paths, and home/variables not expanded by the shell, avoiding scanning the process launch directory by mistake.
fn resolve_directory(parent: &str, cwd: Option<&str>) -> Option<PathBuf> {
    if parent.starts_with(['~', '$']) || parent.chars().any(char::is_control) {
        return None;
    }
    let path = Path::new(parent);
    let directory = if path.is_absolute() {
        path.to_owned()
    } else {
        let cwd = Path::new(cwd?);
        if !cwd.is_absolute() {
            return None;
        }
        cwd.join(path)
    };
    (!is_network_or_device_path(&directory)).then_some(directory)
}

/// Windows only accepts ordinary drive-letter prefixes; UNC and device namespaces may trigger uncancellable remote or device I/O.
/// Recognize mixed separators using platform-resolved prefixes, keeping the existing conservative restriction on verbatim drive paths.
fn is_network_or_device_path(path: &Path) -> bool {
    cfg!(windows)
        && matches!(
            path.components().next(),
            Some(Component::Prefix(prefix)) if !matches!(prefix.kind(), Prefix::Disk(_))
        )
}

/// Unix filters by file execute bit; Windows only accepts system PATHEXT or PowerShell script extensions.
fn is_executable(name: &str, metadata: &std::fs::Metadata) -> bool {
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = name;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        let Some(extension) = Path::new(name).extension().and_then(|value| value.to_str()) else {
            return false;
        };
        let extensions =
            std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
        extension.eq_ignore_ascii_case("ps1")
            || extensions.split(';').any(|value| {
                value
                    .trim_start_matches('.')
                    .eq_ignore_ascii_case(extension)
            })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = name;
        false
    }
}

/// Generate stable candidate IDs and token ranges; final append legitimacy is still uniformly re-validated by the aggregator.
fn local_candidate(
    request: &CommandSuggestionRequest,
    prefix: &ParsedPrefix,
    provider: SuggestionProviderKind,
    display: &str,
    replacement: String,
    description: &str,
    score: f64,
) -> CommandSuggestionCandidate {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    provider.hash(&mut hasher);
    request.cwd.hash(&mut hasher);
    display.hash(&mut hasher);
    let id = format!("local:{:016x}", hasher.finish());
    CommandSuggestionCandidate {
        id: id.clone(),
        provider,
        activation: CommandSuggestionActivation::Insert,
        display_text: display.to_owned(),
        replacement_text: replacement,
        replacement_range: CommandSuggestionReplacementRange {
            start: prefix.token.start,
            end: request.cursor,
        },
        suffix: String::new(),
        score,
        sensitivity: CommandSuggestionSensitivity::Normal,
        description: Some(description.to_owned()),
        source_explanation: Some(description.to_owned()),
        merged_source_explanations: Vec::new(),
        source_id: Some(id),
        allowed_presentations: CommandSuggestionCandidate::allowed_for(
            CommandSuggestionSensitivity::Normal,
        ),
        accept_boundaries: Vec::new(),
        context_key: request.context_key.clone(),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/local_command_suggestion_sources.rs"]
mod tests;
