//! Git suggestions only query local refs and remote names; status arguments come from a fixed candidate table.
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_application::{AppError, AppResult};
use kerminal_domain::{
    commands::{CommandSuggestionCandidate, CommandSuggestionRequest, SuggestionProviderKind},
    identity::HostId,
};

use super::{
    MAX_GIT_REFS, RemoteCommandSuggestionProvider, candidate, command_cache_key_for_git,
    prefix_score,
    syntax::{ParsedPrefix, ShellFamily},
};

const GIT_SUBCOMMANDS: &[&str] = &[
    "add",
    "branch",
    "checkout",
    "cherry-pick",
    "clone",
    "commit",
    "diff",
    "fetch",
    "init",
    "log",
    "merge",
    "pull",
    "push",
    "rebase",
    "remote",
    "reset",
    "restore",
    "revert",
    "show",
    "stash",
    "status",
    "switch",
    "tag",
    "worktree",
];

const STATUS_OPTIONS: &[&str] = &[
    "--branch",
    "--ignored",
    "--porcelain",
    "--porcelain=v1",
    "--short",
    "--untracked-files=all",
    "-sb",
];

const REF_COMMANDS: &[&str] = &[
    "branch",
    "checkout",
    "cherry-pick",
    "diff",
    "log",
    "merge",
    "rebase",
    "revert",
    "show",
    "switch",
];

/// Distinguish Git cache categories needing live remote queries, so the outer layer can precisely decide cache hits before connecting.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GitRemoteQueryKind {
    Refs,
    Remotes,
}

/// Return the remote Git cache category the current prefix truly needs; static subcommands and status arguments never establish connections.
///
/// @author kongweiguang
pub(super) fn required_remote_query_kind(prefix: &ParsedPrefix) -> Option<GitRemoteQueryKind> {
    let words = prefix
        .preceding_words
        .iter()
        .map(|word| word.value.as_str())
        .collect::<Vec<_>>();
    let typed = prefix.token.value.as_str();
    if words.first().copied() != Some("git") || typed.starts_with('-') {
        return None;
    }
    if words.len() == 2 && REF_COMMANDS.contains(&words[1]) {
        return Some(GitRemoteQueryKind::Refs);
    }
    if words.len() == 2 && matches!(words[1], "fetch" | "pull" | "push") {
        return Some(GitRemoteQueryKind::Remotes);
    }
    if words.len() == 3 && matches!(words[1], "fetch" | "pull" | "push") {
        return Some(GitRemoteQueryKind::Refs);
    }
    None
}

/// Git prefixes only trigger fixed subcommands, status arguments or read-only refs queries when the command is really git.
/// On cache hit, reuse cached results directly, never requiring the outer layer to establish a new SSH connection first.
///
/// @author kongweiguang
pub(super) async fn suggestions(
    provider: &RemoteCommandSuggestionProvider,
    query: &super::RemoteSuggestionQuery<'_>,
) -> AppResult<Vec<CommandSuggestionCandidate>> {
    let request = query.request;
    let prefix = query.prefix;
    let host_id = query.host_id;
    let words = prefix
        .preceding_words
        .iter()
        .map(|word| word.value.as_str())
        .collect::<Vec<_>>();
    if words.first().copied() != Some("git") {
        return Ok(Vec::new());
    }

    let typed = &prefix.token.value;
    let mut candidates = Vec::new();
    if words.len() == 1 {
        candidates.extend(static_candidates(
            query,
            typed,
            GIT_SUBCOMMANDS,
            "Git 子命令",
            "subcommand",
        ));
    } else if words.len() == 2
        && words[1] == "status"
        && (typed.is_empty() || typed.starts_with('-'))
    {
        candidates.extend(static_candidates(
            query,
            typed,
            STATUS_OPTIONS,
            "Git status 参数",
            "status-option",
        ));
    } else if words.len() == 2 && REF_COMMANDS.contains(&words[1]) && !typed.starts_with('-') {
        if let Some(refs) = git_refs(provider, query).await? {
            candidates.extend(ref_candidates(
                request,
                prefix,
                host_id,
                &refs,
                typed,
                prefix.shell,
            ));
        }
    } else if words.len() == 2
        && matches!(words[1], "fetch" | "pull" | "push")
        && !typed.starts_with('-')
    {
        if let Some(remotes) = git_remotes(provider, query).await? {
            let remote_names = remotes.iter().map(String::as_str).collect::<Vec<_>>();
            candidates.extend(static_candidates(
                query,
                typed,
                &remote_names,
                "Git remote",
                "remote-name",
            ));
        }
    } else if words.len() == 3
        && matches!(words[1], "fetch" | "pull" | "push")
        && !typed.starts_with('-')
        && let Some(refs) = git_refs(provider, query).await?
    {
        candidates.extend(ref_candidates(
            request,
            prefix,
            host_id,
            &refs,
            typed,
            prefix.shell,
        ));
    }
    Ok(candidates)
}

/// Cache fixed Git operation results for 60 seconds; check cache before relying on the lease, first miss only invokes read-only argv.
///
/// @author kongweiguang
async fn git_refs(
    provider: &RemoteCommandSuggestionProvider,
    query: &super::RemoteSuggestionQuery<'_>,
) -> AppResult<Option<Arc<Vec<String>>>> {
    let request = query.request;
    let host_id = query.host_id;
    let cancellation = query.cancellation;
    let operation_deadline = query.operation_deadline;
    if !request
        .cwd
        .as_deref()
        .is_some_and(super::is_absolute_remote_cwd)
    {
        return Ok(None);
    }
    let key = command_cache_key_for_git(host_id, request);
    if let Some(refs) = provider.git_refs.get(&key).await {
        return Ok(Some(refs));
    }
    if provider.git_refs.is_backing_off(&key).await {
        return Err(AppError::infrastructure("远端 Git 引用暂不可用"));
    }
    if query.lease.is_none() {
        return Ok(None);
    }
    let gate = provider.git_refs.gate(&key);
    let guard = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(kerminal_application::AppError::cancelled("Git 建议查询已取消")),
        _ = tokio::time::sleep_until(operation_deadline) => return Err(AppError::timeout("远端 Git 引用查询超时")),
        guard = super::cache::lock_gate(gate, cancellation) => guard,
    };
    let Some(_guard) = guard else {
        return Err(kerminal_application::AppError::cancelled(
            "Git 建议查询已取消",
        ));
    };
    if let Some(refs) = provider.git_refs.get(&key).await {
        return Ok(Some(refs));
    }
    if provider.git_refs.is_backing_off(&key).await {
        return Err(AppError::infrastructure("远端 Git 引用暂不可用"));
    }

    let output = provider
        .execute_read_only(
            query,
            super::ReadOnlyCommand {
                source: SuggestionProviderKind::Git,
                program: "git",
                arguments: vec![
                    "for-each-ref".to_owned(),
                    "--format=%(refname:short)".to_owned(),
                    "--sort=-committerdate".to_owned(),
                    format!("--count={MAX_GIT_REFS}"),
                    "refs/heads".to_owned(),
                    "refs/remotes".to_owned(),
                    "refs/tags".to_owned(),
                ],
                working_directory: request.cwd.clone(),
            },
        )
        .await;
    let output = match output {
        Ok(output) => output,
        Err(error) => {
            if !cancellation.is_cancelled() {
                provider
                    .git_refs
                    .mark_failure(key, super::REMOTE_FAILURE_BACKOFF)
                    .await;
            }
            return Err(error);
        }
    };
    let Some(output) = output else {
        provider
            .git_refs
            .mark_failure(key, super::REMOTE_FAILURE_BACKOFF)
            .await;
        return Err(AppError::remote_exit(None));
    };
    let Ok(output) = std::str::from_utf8(&output) else {
        provider
            .git_refs
            .mark_failure(key, super::REMOTE_FAILURE_BACKOFF)
            .await;
        return Err(AppError::remote_exit(None));
    };
    let mut refs = output
        .lines()
        .filter(|line| !line.is_empty() && !line.chars().any(char::is_control))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    refs.dedup();
    refs.truncate(MAX_GIT_REFS);
    provider.git_refs.insert(key, refs).await;
    Ok(provider
        .git_refs
        .get(&command_cache_key_for_git(host_id, request))
        .await)
}

/// Remote names serve the first argument of fetch/pull/push; check cache before relying on the lease, never loading credentials or expanding remote URLs.
///
/// @author kongweiguang
async fn git_remotes(
    provider: &RemoteCommandSuggestionProvider,
    query: &super::RemoteSuggestionQuery<'_>,
) -> AppResult<Option<Arc<Vec<String>>>> {
    let request = query.request;
    let host_id = query.host_id;
    let cancellation = query.cancellation;
    let operation_deadline = query.operation_deadline;
    if !request
        .cwd
        .as_deref()
        .is_some_and(super::is_absolute_remote_cwd)
    {
        return Ok(None);
    }
    let key = command_cache_key_for_git(host_id, request);
    if let Some(remotes) = provider.git_remotes.get(&key).await {
        return Ok(Some(remotes));
    }
    if provider.git_remotes.is_backing_off(&key).await {
        return Err(AppError::infrastructure("远端 Git remote 暂不可用"));
    }
    if query.lease.is_none() {
        return Ok(None);
    }
    let gate = provider.git_remotes.gate(&key);
    let guard = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(kerminal_application::AppError::cancelled("Git 建议查询已取消")),
        _ = tokio::time::sleep_until(operation_deadline) => return Err(AppError::timeout("远端 Git remote 查询超时")),
        guard = super::cache::lock_gate(gate, cancellation) => guard,
    };
    let Some(_guard) = guard else {
        return Err(kerminal_application::AppError::cancelled(
            "Git 建议查询已取消",
        ));
    };
    if let Some(remotes) = provider.git_remotes.get(&key).await {
        return Ok(Some(remotes));
    }
    if provider.git_remotes.is_backing_off(&key).await {
        return Err(AppError::infrastructure("远端 Git remote 暂不可用"));
    }

    let output = provider
        .execute_read_only(
            query,
            super::ReadOnlyCommand {
                source: SuggestionProviderKind::Git,
                program: "git",
                arguments: vec!["remote".to_owned()],
                working_directory: request.cwd.clone(),
            },
        )
        .await;
    let output = match output {
        Ok(output) => output,
        Err(error) => {
            if !cancellation.is_cancelled() {
                provider
                    .git_remotes
                    .mark_failure(key, super::REMOTE_FAILURE_BACKOFF)
                    .await;
            }
            return Err(error);
        }
    };
    let Some(output) = output else {
        provider
            .git_remotes
            .mark_failure(key, super::REMOTE_FAILURE_BACKOFF)
            .await;
        return Err(AppError::remote_exit(None));
    };
    let Ok(output) = std::str::from_utf8(&output) else {
        provider
            .git_remotes
            .mark_failure(key, super::REMOTE_FAILURE_BACKOFF)
            .await;
        return Err(AppError::remote_exit(None));
    };
    let mut remotes = output
        .lines()
        .filter(|line| !line.is_empty() && !line.chars().any(char::is_control))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    remotes.sort();
    remotes.dedup();
    remotes.truncate(100);
    provider.git_remotes.insert(key, remotes).await;
    Ok(provider
        .git_remotes
        .get(&command_cache_key_for_git(host_id, request))
        .await)
}

/// Safe ASCII Git tokens keep legacy bare substitution; command option prefixes are never quoted as suggestions, other names go through the existing escaper.
///
/// @author kongweiguang
fn quote_git_reference(reference: &str, _shell: ShellFamily) -> Option<&str> {
    if reference.starts_with('-') {
        return None;
    }
    Some(reference)
}

/// Bind refs names matching the prefix to the user's cursor position while preventing shell metacharacter execution.
/// Plain refs keep legacy bare substitution; refs with special characters use trusted shell dialect quoting.
///
/// @author kongweiguang
fn ref_candidates(
    request: &CommandSuggestionRequest,
    prefix: &ParsedPrefix,
    host_id: &HostId,
    refs: &[String],
    typed: &str,
    shell: ShellFamily,
) -> Vec<CommandSuggestionCandidate> {
    refs.iter()
        .filter(|reference| reference.starts_with(typed))
        .filter_map(|reference| {
            let value = quote_git_reference(reference, shell)?;
            let replacement =
                super::syntax::append_literal(&request.input, request.cursor, prefix, value)?;
            Some(candidate(
                super::CandidateContext {
                    request,
                    provider: SuggestionProviderKind::Git,
                    token_start: prefix.token.start,
                },
                reference.clone(),
                replacement,
                "Git 引用",
                prefix_score(typed, reference, false) - 0.05,
                &format!("{}:{}", host_id.as_str(), reference),
            ))
        })
        .collect()
}

/// The fixed word list only provides common subcommand and status-argument hints, never executing git status or user input.
fn static_candidates(
    query: &super::RemoteSuggestionQuery<'_>,
    typed: &str,
    choices: &[&str],
    description: &'static str,
    identity: &str,
) -> Vec<CommandSuggestionCandidate> {
    let request = query.request;
    let prefix = query.prefix;
    let host_id = query.host_id;
    choices
        .iter()
        .copied()
        .filter(|choice| choice.starts_with(typed))
        .filter_map(|choice| {
            let replacement =
                super::syntax::append_literal(&request.input, request.cursor, prefix, choice)?;
            Some(candidate(
                super::CandidateContext {
                    request,
                    provider: SuggestionProviderKind::Git,
                    token_start: prefix.token.start,
                },
                choice.to_owned(),
                replacement,
                description,
                prefix_score(typed, choice, false) - 0.02,
                &format!("{}:{identity}:{choice}", host_id.as_str()),
            ))
        })
        .collect()
}
