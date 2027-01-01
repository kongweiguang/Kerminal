//! SSH executable command suggestions come from a fixed PATH query plus one level of SFTP directory entries.
//!
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc};

use kerminal_application::AppResult;
use kerminal_domain::{
    commands::{CommandSuggestionCandidate, SuggestionProviderKind},
    files::FileEntryKind,
};

use super::{
    CandidateContext, MAX_COMMAND_ENTRIES, MAX_PATH_DIRECTORIES, RemoteCommandSuggestionProvider,
    RemoteSuggestionQuery, candidate, prefix_score,
    syntax::{ParsedPrefix, ShellFamily, is_command_position},
};

const POSIX_PATH_PROBE: &str = "printenv";
const POWERSHELL_PATH_PROBE: &str = "Get-Item";
const POWERSHELL_PATH_ARGUMENT: &str = "Env:Path";
const POSIX_BUILTINS: &[&str] = &[
    "alias", "bg", "break", "cd", "command", "continue", "echo", "eval", "exec", "exit", "export",
    "false", "fg", "getopts", "hash", "jobs", "kill", "printf", "pwd", "read", "readonly",
    "return", "set", "shift", "source", "test", "times", "trap", "true", "type", "ulimit", "umask",
    "unalias", "unset", "wait",
];

/// Only request the trusted SSH shell kind when a bare command name awaits completion; empty prefixes never scan the whole PATH.
pub(super) fn requires_remote_query(prefix: &ParsedPrefix) -> bool {
    is_command_position(prefix)
        && !prefix.token.value.is_empty()
        && !prefix.token.value.contains('/')
        && !prefix.token.value.contains('\\')
}

/// Only complete executable names on the first shell token, avoiding mistaking command arguments for PATH queries.
/// On cache hit, reuse the host's verified shell identity without requiring the outer layer to connect first.
///
/// @author kongweiguang
pub(super) async fn suggestions(
    provider: &RemoteCommandSuggestionProvider,
    query: &RemoteSuggestionQuery<'_>,
) -> AppResult<Vec<CommandSuggestionCandidate>> {
    let request = query.request;
    let prefix = query.prefix;
    let host_id = query.host_id;
    let Some((shell_kind, shell_dialect)) = query.trusted_shell else {
        return Ok(Vec::new());
    };
    if !matches!(
        shell_kind,
        kerminal_application::connections::RemoteShellKind::Bash
            | kerminal_application::connections::RemoteShellKind::Zsh
            | kerminal_application::connections::RemoteShellKind::Fish
            | kerminal_application::connections::RemoteShellKind::PowerShell
    ) || shell_dialect == kerminal_domain::connections::RemoteShellDialect::Unknown
        || !is_command_position(prefix)
    {
        return Ok(Vec::new());
    }
    let typed = &prefix.token.value;
    if typed.contains('/') || typed.contains('\\') {
        return Ok(Vec::new());
    }
    let names = executable_names(provider, query).await?;
    let Some(names) = names else {
        return Ok(Vec::new());
    };
    let mut candidates = names
        .iter()
        .filter(|name| name.starts_with(typed))
        .filter_map(|name| {
            let replacement =
                super::syntax::append_literal(&request.input, request.cursor, prefix, name)?;
            let score = prefix_score(typed, name, false) - 0.1;
            Some(candidate(
                CandidateContext {
                    request,
                    provider: SuggestionProviderKind::RemoteCommand,
                    token_start: prefix.token.start,
                },
                name.clone(),
                replacement,
                "远端可执行命令",
                score,
                &format!("{}:{}", host_id.as_str(), name),
            ))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.display_text.cmp(&right.display_text))
    });
    candidates.truncate(MAX_COMMAND_ENTRIES.min(100));
    Ok(candidates)
}

/// Read PATH through one fixed argv, then enumerate at most twelve directories accepting only explicit executable file attributes.
/// Check cache and backoff first — a hit returns with zero connects; on miss, prefer reusing the current lease's single SFTP channel to scan all PATH directories.
///
/// @author kongweiguang
async fn executable_names(
    provider: &RemoteCommandSuggestionProvider,
    query: &RemoteSuggestionQuery<'_>,
) -> AppResult<Option<Arc<Vec<String>>>> {
    let request = query.request;
    let shell = query.prefix.shell;
    let host_id = query.host_id;
    let cancellation = query.cancellation;
    let operation_deadline = query.operation_deadline;
    let key = RemoteCommandSuggestionProvider::command_cache_key(host_id, request);
    if let Some(names) = provider.executables.get(&key).await {
        return Ok(Some(names));
    }
    if provider.executables.is_backing_off(&key).await {
        return Err(kerminal_application::AppError::infrastructure(
            "远端命令建议暂不可用",
        ));
    }
    if query.lease.is_none() {
        return Ok(None);
    }
    let gate = provider.executables.gate(&key);
    let guard = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(kerminal_application::AppError::cancelled("远端命令建议已取消")),
        _ = tokio::time::sleep_until(operation_deadline) => return Err(kerminal_application::AppError::timeout("远端命令建议查询超时")),
        guard = super::cache::lock_gate(gate, cancellation) => guard,
    };
    let Some(_guard) = guard else {
        return Err(kerminal_application::AppError::cancelled(
            "远端命令建议已取消",
        ));
    };
    if let Some(names) = provider.executables.get(&key).await {
        return Ok(Some(names));
    }
    if provider.executables.is_backing_off(&key).await {
        return Err(kerminal_application::AppError::infrastructure(
            "远端命令建议暂不可用",
        ));
    }

    let (program, arguments) = match shell {
        ShellFamily::Posix | ShellFamily::Fish => (POSIX_PATH_PROBE, vec!["PATH".to_owned()]),
        ShellFamily::PowerShell => (
            POWERSHELL_PATH_PROBE,
            vec![POWERSHELL_PATH_ARGUMENT.to_owned()],
        ),
        ShellFamily::Unknown => return Ok(None),
    };
    let path_output = provider
        .execute_read_only(
            query,
            super::ReadOnlyCommand {
                source: SuggestionProviderKind::RemoteCommand,
                program,
                arguments,
                // PATH scanning is independent of the current working directory; `request.cwd` is not passed so deleted directories or stale mounts cannot fail the probe.
                working_directory: None,
            },
        )
        .await;
    let path_output = match path_output {
        Ok(output) => output,
        Err(error) => {
            if !cancellation.is_cancelled() {
                provider
                    .executables
                    .mark_failure(key, super::REMOTE_FAILURE_BACKOFF)
                    .await;
            }
            return Err(error);
        }
    };
    let Some(path_output) = path_output else {
        provider
            .executables
            .mark_failure(key, super::REMOTE_FAILURE_BACKOFF)
            .await;
        return Err(kerminal_application::AppError::remote_exit(None));
    };
    let Some(path_line) = path_value(&path_output, shell) else {
        provider
            .executables
            .mark_failure(key, super::REMOTE_FAILURE_BACKOFF)
            .await;
        return Err(kerminal_application::AppError::remote_exit(None));
    };
    if path_line.len() > 8 * 1024 || path_line.chars().any(char::is_control) {
        provider
            .executables
            .mark_failure(key, super::REMOTE_FAILURE_BACKOFF)
            .await;
        return Err(kerminal_application::AppError::remote_exit(None));
    }

    let mut directories = Vec::new();
    for path in path_directories(&path_line, shell) {
        if !directories
            .iter()
            .any(|existing: &kerminal_domain::files::RemotePath| existing == &path)
        {
            directories.push(path);
        }
        if directories.len() >= MAX_PATH_DIRECTORIES {
            break;
        }
    }

    let mut names = HashSet::new();
    if shell == ShellFamily::Posix {
        names.extend(POSIX_BUILTINS.iter().map(|name| (*name).to_owned()));
    }
    let (directory_results, completed_all_directories) = match provider
        .batch_directory_entries(
            SuggestionProviderKind::RemoteCommand,
            host_id,
            &directories,
            query.lease,
            cancellation,
            operation_deadline,
        )
        .await
    {
        Ok(result) => result,
        Err(error) => {
            if !cancellation.is_cancelled() {
                provider
                    .executables
                    .mark_failure(key, super::REMOTE_FAILURE_BACKOFF)
                    .await;
            }
            return Err(error);
        }
    };
    for entries in directory_results {
        names.extend(
            entries
                .iter()
                .filter(|entry| {
                    matches!(entry.kind, FileEntryKind::File | FileEntryKind::Symlink)
                        && entry.executable
                })
                .map(|entry| entry.name.clone()),
        );
    }

    let mut names = names.into_iter().collect::<Vec<_>>();
    names.sort();
    names.truncate(MAX_COMMAND_ENTRIES);
    if completed_all_directories {
        provider
            .executables
            .insert(key.clone(), names.clone())
            .await;
        Ok(provider.executables.get(&key).await)
    } else if names.is_empty() {
        provider
            .executables
            .mark_failure(key, super::REMOTE_FAILURE_BACKOFF)
            .await;
        provider.mark_host_failure(host_id, false).await;
        query.mark_host_failure_recorded();
        Ok(None)
    } else {
        // When the total budget is exhausted, return only the partial results scanned so far, record short backoff for the current key and host,
        // and mark this request as having recorded host cooldown, so `suggest()` does not mistake it for full success and zero the cooldown.
        provider
            .executables
            .mark_failure(key, super::REMOTE_FAILURE_BACKOFF)
            .await;
        provider.mark_host_failure(host_id, false).await;
        query.mark_host_failure_recorded();
        Ok(Some(Arc::new(names)))
    }
}

/// Only accept untruncated, trusted shell PATH output; PowerShell's formatted tables require extracting value columns by column name.
fn path_value(output: &[u8], shell: ShellFamily) -> Option<String> {
    let text = std::str::from_utf8(output).ok()?;
    let value = match shell {
        ShellFamily::Posix | ShellFamily::Fish => {
            text.lines().next()?.trim_end_matches('\r').to_owned()
        }
        ShellFamily::PowerShell => text.lines().find_map(|line| {
            let line = line.trim_start();
            let (name, value) = line.split_once(char::is_whitespace)?;
            name.eq_ignore_ascii_case("Path")
                .then(|| value.trim().trim_end_matches('\r').to_owned())
        })?,
        ShellFamily::Unknown => return None,
    };
    if value.is_empty() || value.ends_with("...") || value.ends_with('…') {
        return None;
    }
    Some(value)
}

/// Constrain PATH entries to absolute paths representable as POSIX SFTP RemotePath, skipping relative or unexpanded variables.
fn path_directories(value: &str, shell: ShellFamily) -> Vec<kerminal_domain::files::RemotePath> {
    let delimiter = match shell {
        ShellFamily::Posix | ShellFamily::Fish => ':',
        ShellFamily::PowerShell if value.contains(';') || looks_like_windows_path(value) => ';',
        ShellFamily::PowerShell => ':',
        ShellFamily::Unknown => return Vec::new(),
    };
    value
        .split(delimiter)
        .filter_map(|entry| path_directory(entry, shell))
        .take(MAX_PATH_DIRECTORIES)
        .collect()
}

/// Windows drive paths map to the `/C:/...` form common in OpenSSH SFTP; UNC and relative paths stay closed.
fn path_directory(entry: &str, shell: ShellFamily) -> Option<kerminal_domain::files::RemotePath> {
    let entry = entry.trim();
    if entry.is_empty() || entry.chars().any(char::is_control) {
        return None;
    }
    if entry.starts_with('/') {
        return super::parse_remote_path(entry);
    }
    if shell != ShellFamily::PowerShell
        || entry.starts_with('\\')
        || entry.starts_with('%')
        || entry.starts_with('$')
        || entry.starts_with('~')
    {
        return None;
    }
    let bytes = entry.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || !matches!(bytes[2], b'\\' | b'/')
    {
        return None;
    }
    let tail = entry[3..].replace('\\', "/");
    let normalized = if tail.is_empty() {
        format!("/{}/", &entry[..2])
    } else {
        format!("/{}/{}", &entry[..2], tail)
    };
    super::parse_remote_path(&normalized)
}

/// Only interpret PATH separators as Windows semicolons when the string starts with a genuine drive-letter absolute path.
fn looks_like_windows_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}
