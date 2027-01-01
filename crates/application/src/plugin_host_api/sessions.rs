//! Plugin backend terminal capabilities (`terminal.*`), `SessionOwner::Service` generation-level isolation and cascading cleanup, and `session.lifecycle` event distribution.
//!
//! All PTYs created by plugins use the
//! `SessionOwner::Service { name: "plugin:<plugin_id>:<generation>" }` encoding based on the
//! generation. Plugins can only operate on sessions belonging to themselves and the current
//! generation. When a plugin stops, crashes, or is unmounted, old sessions are safely closed in
//! order of generation, ensuring that new sessions in the next generation are not accidentally
//! killed during restarting.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use kerminal_domain::{
    identity::{HostId, SessionId},
    plugins::PluginId,
    sessions::{
        LocalSessionTarget, SessionInfo, SessionLifecycle, SessionOwner, SessionTarget,
        SshSessionTarget, TerminalSize,
    },
};
use kerminal_plugin_protocol::error_code;
use serde_json::{Map, Value, json};
use tokio::time::{Instant as TokioInstant, timeout_at};
use tokio_util::sync::CancellationToken;

use crate::{
    AppResult,
    plugin_ports::PluginHostError,
    preferences::ProfileService,
    sessions::{
        CreateSessionRequest, DEFAULT_SESSION_CLOSE_BUDGET, PlainTextSnapshotRequest,
        SessionChangeKind, SessionFilter, SessionService,
    },
};

use super::{PluginEventSubscriptions, host_error, map_app_error};

const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;
const DEFAULT_CREATE_TIMEOUT_MS: u64 = 30_000;
const MIN_TIMEOUT_MS: u64 = 100;
const MAX_TIMEOUT_MS: u64 = 300_000;
const MAX_WRITE_BYTES: usize = 1024 * 1024;
const DEFAULT_SNAPSHOT_BYTES: usize = 24 * 1024;
const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;
const MAX_SNAPSHOT_LINES: usize = 10_000;
const EVENT_PUBLISH_BUDGET: Duration = Duration::from_secs(2);

/// Construct a prefix for the session history of plugin services without generation, and retain it for read-only compatibility verification.
///
/// The new backend terminals should use [`plugin_session_owner`] to carry the precise generation information.
///
/// @author kongweiguang
pub fn plugin_service_owner(plugin: &PluginId) -> SessionOwner {
    SessionOwner::Service {
        name: format!("plugin:{}", plugin.as_str()),
    }
}

/// Construct a plugin service session identification (`plugin:<plugin_id>:<generation>`) that
/// carries the generation-based encoding. At the same time, isolate sessions from different
/// generations after rapid restarts due to crashes of UI/Agent/MCP, other plugins, or the same
/// plugin.
///
/// @author kongweiguang
pub fn plugin_session_owner(plugin: &PluginId, generation: u64) -> SessionOwner {
    SessionOwner::Service {
        name: format!("plugin:{}:{generation}", plugin.as_str()),
    }
}

/// Parse the plugin ID and optional process generation from the `SessionOwner::Service` name.
///
/// Compatible with the new format `plugin:<plugin_id>:<generation>` and the old format
/// `plugin:<plugin_id>`; any illegal prefixes or suffixes that cannot be parsed as `u64` will be
/// returned as `None`, to avoid ambiguous prefixes causing unauthorized access.
///
/// @author kongweiguang
pub fn parse_plugin_session_owner(name: &str) -> Option<(&str, Option<u64>)> {
    let rest = name.strip_prefix("plugin:")?;
    if rest.is_empty() {
        return None;
    }
    match rest.split_once(':') {
        None => Some((rest, None)),
        Some((plugin_id, generation_str)) => {
            if plugin_id.is_empty() {
                return None;
            }
            let generation = generation_str.parse::<u64>().ok()?;
            Some((plugin_id, Some(generation)))
        }
    }
}

/// Parse the plugin ID from the `SessionOwner::Service` name; compatible with sessions that have both generation and prefix-free identifiers. Sessions that are not plugin services return `None`.
///
/// @author kongweiguang
pub fn plugin_id_from_service_owner(owner: &SessionOwner) -> Option<&str> {
    match owner {
        SessionOwner::Service { name } => parse_plugin_session_owner(name).map(|(id, _)| id),
        SessionOwner::Ui { .. } | SessionOwner::Agent { .. } | SessionOwner::Mcp => None,
    }
}

/// Determine whether the session belongs to the target plugin and the upper limit of generations; prefixes without any generations in the history are considered as old sessions that need to be reclaimed during cleaning.
///
/// @author kongweiguang
fn session_matches_plugin_generation(
    owner: &SessionOwner,
    plugin: &PluginId,
    max_generation: Option<u64>,
) -> bool {
    let SessionOwner::Service { name } = owner else {
        return false;
    };
    let Some((owner_plugin, session_generation)) = parse_plugin_session_owner(name) else {
        return false;
    };
    if owner_plugin != plugin.as_str() {
        return false;
    }
    match (max_generation, session_generation) {
        (None, _) | (Some(_), None) => true,
        (Some(limit), Some(session_gen)) => session_gen <= limit,
    }
}

/// Map the domain session lifecycle to a masked `session.lifecycle` event payload, ensuring that no paths, credentials, or environment variables are disclosed.
///
/// @author kongweiguang
pub fn session_lifecycle_payload(session: &SessionInfo) -> Value {
    let (owner_kind, service_name) = match &session.owner {
        SessionOwner::Ui { .. } => ("ui", None),
        SessionOwner::Agent { .. } => ("agent", None),
        SessionOwner::Mcp => ("mcp", None),
        SessionOwner::Service { name } => ("service", Some(name.as_str())),
    };
    let lifecycle = match session.lifecycle {
        SessionLifecycle::Starting => "starting",
        SessionLifecycle::Running => "running",
        SessionLifecycle::Closing => "closing",
        SessionLifecycle::Exited => "exited",
        SessionLifecycle::Closed => "closed",
        SessionLifecycle::Failed => "failed",
    };
    let mut payload = json!({
        "sessionId": session.session_id.to_string(),
        "ownerKind": owner_kind,
        "lifecycle": lifecycle,
    });
    if let Some(name) = service_name {
        payload["serviceName"] = json!(name);
    }
    if let Some(exit) = &session.exit_status {
        payload["exitStatus"] = json!({
            "code": exit.code,
            "signal": exit.signal,
            "success": exit.success,
        });
    }
    payload
}

/// Cascade shut down the `SessionOwner::Service` sessions that meet the generation conditions within the absolute deadline for specified plugins.
///
/// - When `max_generation = Some(gen)` is reached, only the old generation sessions with `<= gen`
///   are closed (as well as those without a generation prefix in the history). No new generation
///   sessions created after a quick restart will be accidentally terminated.
/// - Close all sessions under this plugin when `max_generation = None` is triggered.
/// - Even if one of the sessions fails to close or times out, the system will continue to try to reclaim the remaining sessions and keep track of the first error.
///
/// @author kongweiguang
pub async fn cleanup_plugin_sessions_until(
    sessions: &dyn SessionService,
    plugin: &PluginId,
    max_generation: Option<u64>,
    deadline: TokioInstant,
) -> AppResult<usize> {
    let all = sessions.list(SessionFilter::default()).await?;
    let owned = all
        .into_iter()
        .filter(|session| session_matches_plugin_generation(&session.owner, plugin, max_generation))
        .collect();
    close_sessions_until(sessions, owned, deadline).await
}

/// When the host exits or batch plugins are unmounted, all plugins that hold `SessionOwner::Service` sessions will be closed in a cascading manner.
///
/// @author kongweiguang
pub async fn cleanup_all_plugin_sessions_until(
    sessions: &dyn SessionService,
    deadline: TokioInstant,
) -> AppResult<usize> {
    let all = sessions.list(SessionFilter::default()).await?;
    let owned = all
        .into_iter()
        .filter(|session| plugin_id_from_service_owner(&session.owner).is_some())
        .collect();
    close_sessions_until(sessions, owned, deadline).await
}

/// Close each filtered session one by one and record the first cleanup error. Do not skip any sessions that are still active.
///
/// @author kongweiguang
async fn close_sessions_until(
    sessions: &dyn SessionService,
    targets: Vec<SessionInfo>,
    deadline: TokioInstant,
) -> AppResult<usize> {
    let mut closed = 0;
    let mut first_error = None;
    for session in targets {
        if session.lifecycle == SessionLifecycle::Closed {
            continue;
        }
        match sessions.close_until(session.session_id, deadline).await {
            Ok(()) => closed += 1,
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(closed),
    }
}

/// Create a backend terminal owned by the plugin `SessionOwner::Service` and encode the current process generation. Also, initiate the forwarding of lifecycle events.
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_terminal_create(
    plugin: &PluginId,
    generation: u64,
    sessions: Option<&Arc<dyn SessionService>>,
    profiles: Option<&ProfileService>,
    events: &Arc<PluginEventSubscriptions>,
    watcher_cancel: &CancellationToken,
    object: &Map<String, Value>,
    cancellation: CancellationToken,
) -> Result<Value, PluginHostError> {
    let sessions = sessions
        .cloned()
        .ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
    let target = parse_create_target(object, profiles, cancellation.clone()).await?;
    let cols = optional_u16(object, "cols")?.unwrap_or(DEFAULT_COLS);
    let rows = optional_u16(object, "rows")?.unwrap_or(DEFAULT_ROWS);
    let size =
        TerminalSize::new(cols, rows, 0, 0).map_err(|_| host_error(error_code::INVALID_PARAMS))?;
    let timeout_ms = optional_u64(object, "timeoutMs")?
        .unwrap_or(DEFAULT_CREATE_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    let deadline = TokioInstant::now() + Duration::from_millis(timeout_ms);
    let child_cancel = cancellation.child_token();
    let owner = plugin_session_owner(plugin, generation);

    let session = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            child_cancel.cancel();
            return Err(host_error(error_code::CANCELLED));
        }
        result = timeout_at(
            deadline,
            sessions.create_cancellable(
                CreateSessionRequest {
                    target,
                    owner,
                    size,
                    initial_palette: None,
                },
                child_cancel.clone(),
            ),
        ) => match result {
            Ok(Ok(session)) => session,
            Ok(Err(error)) => return Err(map_app_error(error)),
            Err(_) => {
                child_cancel.cancel();
                return Err(host_error(error_code::TIMEOUT));
            }
        }
    };

    let _ = events
        .publish_cancellable(
            "session.lifecycle",
            session_lifecycle_payload(&session),
            Instant::now() + EVENT_PUBLISH_BUDGET,
            CancellationToken::new(),
        )
        .await;
    spawn_session_lifecycle_watcher(
        sessions,
        Arc::clone(events),
        session.clone(),
        watcher_cancel.child_token(),
    );

    Ok(json!({
        "sessionId": session.session_id.to_string(),
        "owner": format!("plugin:{}:{generation}", plugin.as_str()),
        "lifecycle": lifecycle_label(session.lifecycle),
        "cols": session.size.columns(),
        "rows": session.size.rows(),
    }))
}

/// Write UTF-8 data to the backend terminal owned by the plugin; all cross-plugin or cross-generation sessions are rejected.
///
/// @author kongweiguang
pub(super) async fn handle_terminal_write(
    plugin: &PluginId,
    generation: u64,
    sessions: Option<&Arc<dyn SessionService>>,
    object: &Map<String, Value>,
    cancellation: CancellationToken,
) -> Result<Value, PluginHostError> {
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let sessions = sessions
        .cloned()
        .ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
    let session_id = parse_session_id(object)?;
    let data = object
        .get("data")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty() && text.len() <= MAX_WRITE_BYTES)
        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
    let _owned = require_owned_session(sessions.as_ref(), plugin, generation, &session_id).await?;
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let bytes = data.as_bytes().to_vec();
    let byte_len = bytes.len();
    sessions
        .write(session_id, bytes)
        .await
        .map_err(map_app_error)?;
    Ok(json!({ "acknowledgedBytes": byte_len }))
}

/// Read the bounded plain text snapshot of the plugin’s own backend terminal; all sessions across plugins or generations are rejected.
///
/// @author kongweiguang
pub(super) async fn handle_terminal_snapshot(
    plugin: &PluginId,
    generation: u64,
    sessions: Option<&Arc<dyn SessionService>>,
    object: &Map<String, Value>,
    cancellation: CancellationToken,
) -> Result<Value, PluginHostError> {
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let sessions = sessions
        .cloned()
        .ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
    let session_id = parse_session_id(object)?;
    let include_scrollback = match object.get("includeScrollback") {
        None => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?,
    };
    let max_lines = optional_usize(object, "maxLines")?
        .unwrap_or(2000)
        .clamp(1, MAX_SNAPSHOT_LINES);
    let max_bytes = optional_usize(object, "maxBytes")?
        .unwrap_or(DEFAULT_SNAPSHOT_BYTES)
        .clamp(1, MAX_SNAPSHOT_BYTES);
    let _owned = require_owned_session(sessions.as_ref(), plugin, generation, &session_id).await?;
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let snapshot = sessions
        .plaintext_snapshot(
            session_id,
            PlainTextSnapshotRequest {
                include_scrollback,
                max_lines,
                max_bytes: Some(max_bytes),
            },
        )
        .await
        .map_err(map_app_error)?;
    Ok(json!({
        "sessionId": snapshot.session_id.to_string(),
        "text": snapshot.text,
        "firstLine": snapshot.first_line,
        "lineCount": snapshot.line_count,
        "totalScrollbackLines": snapshot.total_scrollback_lines,
        "truncated": snapshot.truncated,
    }))
}

/// Adjust the grid size of the plugin's own backend terminal; sessions across plugins or generations are strictly prohibited.
///
/// @author kongweiguang
pub(super) async fn handle_terminal_resize(
    plugin: &PluginId,
    generation: u64,
    sessions: Option<&Arc<dyn SessionService>>,
    object: &Map<String, Value>,
    cancellation: CancellationToken,
) -> Result<Value, PluginHostError> {
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let sessions = sessions
        .cloned()
        .ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
    let session_id = parse_session_id(object)?;
    let cols =
        optional_u16(object, "cols")?.ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
    let rows =
        optional_u16(object, "rows")?.ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
    let size =
        TerminalSize::new(cols, rows, 0, 0).map_err(|_| host_error(error_code::INVALID_PARAMS))?;
    let _owned = require_owned_session(sessions.as_ref(), plugin, generation, &session_id).await?;
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    sessions
        .resize(session_id, size)
        .await
        .map_err(map_app_error)?;
    Ok(json!({ "cols": cols, "rows": rows }))
}

/// Close the backend session of the plugin within the specified time limit; sessions across plugins or generations are strictly prohibited.
///
/// @author kongweiguang
pub(super) async fn handle_terminal_close(
    plugin: &PluginId,
    generation: u64,
    sessions: Option<&Arc<dyn SessionService>>,
    object: &Map<String, Value>,
    cancellation: CancellationToken,
) -> Result<Value, PluginHostError> {
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let sessions = sessions
        .cloned()
        .ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
    let session_id = parse_session_id(object)?;
    let timeout_ms = optional_u64(object, "timeoutMs")?
        .unwrap_or(DEFAULT_SESSION_CLOSE_BUDGET.as_millis() as u64)
        .clamp(MIN_TIMEOUT_MS, 30_000);
    let _owned = require_owned_session(sessions.as_ref(), plugin, generation, &session_id).await?;
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let deadline = TokioInstant::now() + Duration::from_millis(timeout_ms);
    sessions
        .close_until(session_id.clone(), deadline)
        .await
        .map_err(map_app_error)?;
    Ok(json!({
        "sessionId": session_id.to_string(),
        "closed": true,
    }))
}

/// Subscribe to the `SessionService` change stream for the new plugin session, and publish `session.lifecycle` when the lifecycle changes or the session is closed.
///
/// @author kongweiguang
pub fn spawn_session_lifecycle_watcher(
    sessions: Arc<dyn SessionService>,
    events: Arc<PluginEventSubscriptions>,
    initial: SessionInfo,
    cancellation: CancellationToken,
) {
    tokio::spawn(async move {
        let Ok(mut subscription) = sessions.subscribe(initial.session_id.clone()).await else {
            return;
        };
        let mut last_lifecycle = initial.lifecycle;
        while let Ok(Some(change)) = subscription.recv(&cancellation).await {
            if !matches!(
                change.kind,
                SessionChangeKind::Lifecycle | SessionChangeKind::Closed
            ) {
                continue;
            }
            let current = sessions
                .list(SessionFilter {
                    owner: Some(initial.owner.clone()),
                    target: None,
                })
                .await
                .ok()
                .and_then(|items| {
                    items
                        .into_iter()
                        .find(|item| item.session_id == initial.session_id)
                });
            let snapshot = current.unwrap_or_else(|| SessionInfo {
                lifecycle: if change.kind == SessionChangeKind::Closed {
                    SessionLifecycle::Closed
                } else {
                    last_lifecycle
                },
                ..initial.clone()
            });
            if snapshot.lifecycle == last_lifecycle && change.kind != SessionChangeKind::Closed {
                continue;
            }
            last_lifecycle = snapshot.lifecycle;
            let _ = events
                .publish_cancellable(
                    "session.lifecycle",
                    session_lifecycle_payload(&snapshot),
                    Instant::now() + EVENT_PUBLISH_BUDGET,
                    cancellation.clone(),
                )
                .await;
            if matches!(
                snapshot.lifecycle,
                SessionLifecycle::Closed | SessionLifecycle::Exited | SessionLifecycle::Failed
            ) || change.kind == SessionChangeKind::Closed
            {
                break;
            }
        }
    });
}

/// Strictly verify the ownership of the session: `sessionId` must belong to the current plugin's
/// `SessionOwner::Service`, and must match the current session generation (compatible with older
/// prefixes without generations). This prevents unauthorized operations on other sessions across
/// plugins or between different generations.
///
/// @author kongweiguang
async fn require_owned_session(
    sessions: &dyn SessionService,
    plugin: &PluginId,
    generation: u64,
    session_id: &SessionId,
) -> Result<SessionInfo, PluginHostError> {
    let all = sessions
        .list(SessionFilter::default())
        .await
        .map_err(map_app_error)?;
    let Some(session) = all.into_iter().find(|item| &item.session_id == session_id) else {
        return Err(host_error(error_code::STALE));
    };
    let SessionOwner::Service { name } = &session.owner else {
        return Err(host_error(error_code::PERMISSION_DENIED));
    };
    let Some((owner_plugin, owner_generation)) = parse_plugin_session_owner(name) else {
        return Err(host_error(error_code::PERMISSION_DENIED));
    };
    if owner_plugin != plugin.as_str() {
        return Err(host_error(error_code::PERMISSION_DENIED));
    }
    if owner_generation.is_some_and(|session_gen| session_gen != generation) {
        return Err(host_error(error_code::STALE));
    }
    Ok(session)
}

/// Parse and verify the target parameters of `terminal.create` (only supports `local` and `ssh`; control characters are not allowed).
///
/// @author kongweiguang
async fn parse_create_target(
    object: &Map<String, Value>,
    profiles: Option<&ProfileService>,
    cancellation: CancellationToken,
) -> Result<SessionTarget, PluginHostError> {
    let target_kind = match object.get("target") {
        None => "local",
        Some(value) => value
            .as_str()
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?,
    };
    let cwd = match object.get("cwd") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let text = value
                .as_str()
                .filter(|text| !text.trim().is_empty() && !text.chars().any(char::is_control))
                .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
            Some(PathBuf::from(text))
        }
    };
    match target_kind {
        "local" => {
            if object.contains_key("hostId") {
                return Err(host_error(error_code::INVALID_PARAMS));
            }
            let program = match object.get("program").or_else(|| object.get("shell")) {
                None | Some(Value::Null) => None,
                Some(value) => {
                    let text = value
                        .as_str()
                        .filter(|text| {
                            !text.trim().is_empty() && !text.chars().any(char::is_control)
                        })
                        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
                    Some(OsString::from(text))
                }
            };
            let args = match object.get("args") {
                None | Some(Value::Null) => Vec::new(),
                Some(value) => value
                    .as_array()
                    .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .filter(|text| !text.chars().any(char::is_control))
                            .map(OsString::from)
                            .ok_or_else(|| host_error(error_code::INVALID_PARAMS))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            };
            let mut local = if let Some(program) = program {
                LocalSessionTarget {
                    program,
                    args,
                    working_directory: None,
                    environment: BTreeMap::new(),
                }
            } else {
                if !args.is_empty() {
                    return Err(host_error(error_code::INVALID_PARAMS));
                }
                if cancellation.is_cancelled() {
                    return Err(host_error(error_code::CANCELLED));
                }
                let profiles = profiles.ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
                profiles
                    .default_local_session_target()
                    .await
                    .map_err(map_app_error)?
            };
            if let Some(cwd) = cwd {
                local.working_directory = Some(cwd);
            }
            Ok(SessionTarget::Local(local))
        }
        "ssh" => {
            if object.contains_key("program") || object.contains_key("shell") {
                return Err(host_error(error_code::INVALID_PARAMS));
            }
            let raw_host = object
                .get("hostId")
                .and_then(Value::as_str)
                .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
            let host_id =
                HostId::parse(raw_host).map_err(|_| host_error(error_code::INVALID_PARAMS))?;
            Ok(SessionTarget::Ssh(SshSessionTarget {
                host_id,
                working_directory: cwd,
                command: None,
            }))
        }
        _ => Err(host_error(error_code::INVALID_PARAMS)),
    }
}

/// Parsing the required `sessionId` field is necessary to prevent empty strings or invalid UUIDs from being processed by the service layer.
///
/// @author kongweiguang
fn parse_session_id(object: &Map<String, Value>) -> Result<SessionId, PluginHostError> {
    let raw = object
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
    SessionId::parse(raw).map_err(|_| host_error(error_code::INVALID_PARAMS))
}

/// Reads a optional 16-bit unsigned integer parameter. If the type is incorrect or there is an overflow, `INVALID_PARAMS` will be returned.
///
/// @author kongweiguang
fn optional_u16(object: &Map<String, Value>, key: &str) -> Result<Option<u16>, PluginHostError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|number| u16::try_from(number).ok())
            .map(Some)
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS)),
    }
}

/// Reads a optional 64-bit unsigned integer parameter; returns `INVALID_PARAMS` for non-positive integer values.
///
/// @author kongweiguang
fn optional_u64(object: &Map<String, Value>, key: &str) -> Result<Option<u64>, PluginHostError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS)),
    }
}

/// Read the optional `usize` limit parameter. Avoid using negative or floating-point values that could cause memory boundaries to be violated.
///
/// @author kongweiguang
fn optional_usize(
    object: &Map<String, Value>,
    key: &str,
) -> Result<Option<usize>, PluginHostError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|number| usize::try_from(number).ok())
            .map(Some)
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS)),
    }
}

/// Converts the enumeration of the session lifecycle into a stable, lowercase string.
///
/// @author kongweiguang
fn lifecycle_label(lifecycle: SessionLifecycle) -> &'static str {
    match lifecycle {
        SessionLifecycle::Starting => "starting",
        SessionLifecycle::Running => "running",
        SessionLifecycle::Closing => "closing",
        SessionLifecycle::Exited => "exited",
        SessionLifecycle::Closed => "closed",
        SessionLifecycle::Failed => "failed",
    }
}
