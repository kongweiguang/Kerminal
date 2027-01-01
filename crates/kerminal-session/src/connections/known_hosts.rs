//! The OpenSSH known_hosts persistence adapter utilizes application-side storage locks and atomic replacement mechanisms to ensure stability.
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{HostKeyIdentity, HostKeyStatus, KnownHostsRepository},
};
use kerminal_domain::connections::HostEndpoint;
use russh::keys::{HashAlg, known_hosts, ssh_key::PublicKey};

use kerminal_storage::storage::{
    AtomicCommitError, CommitMode, StorageCoordinator, StorageLockError, commit_staged_file,
};

const KNOWN_HOSTS_FILE: &str = "known_hosts";
const MAX_KNOWN_HOSTS_BYTES: u64 = 4 * 1024 * 1024;
const MAX_STAGED_FILE_ATTEMPTS: usize = 16;
static STAGING_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Bind the OpenSSH known_hosts file to a unified user data directory. The read-only mode is available for use by sandboxes or restricted hosts.
pub struct KnownHostsStore {
    storage: StorageCoordinator,
    writable: bool,
}

impl KnownHostsStore {
    /// The shared storage coordinator is injected through the composition root. The known_hosts file always uses the standard file name located in its root directory.
    pub fn new(storage: StorageCoordinator, writable: bool) -> Self {
        Self { storage, writable }
    }
}

#[async_trait]
impl KnownHostsRepository for KnownHostsStore {
    /// Keys are read and categorized under the protection of shared storage locks. Russh is responsible for ensuring that the OpenSSH host name matches the generated hash value.
    async fn inspect(
        &self,
        endpoint: &HostEndpoint,
        identity: &HostKeyIdentity,
    ) -> AppResult<HostKeyStatus> {
        let endpoint = endpoint.clone();
        let identity = identity.clone();
        let storage = self.storage.clone();
        tokio::task::spawn_blocking(move || {
            let _storage_lock = storage.lock().map_err(storage_lock_error)?;
            let path = storage.root().join(KNOWN_HOSTS_FILE);
            // The classification task is entrusted to Russh’s matcher. However, symbolic links and extremely large files are still rejected based on the shared read boundary criteria.
            read_known_hosts(&path)?;
            classify_key(&endpoint, &identity, &path)
        })
        .await
        .map_err(|error| {
            AppError::infrastructure_with_source("SSH known_hosts 读取任务失败", error)
        })?
    }

    /// After the revocation of markers in the strict mode, classification can be performed again. The automatic trust paths remain compatible with their original semantics.
    async fn inspect_strict(
        &self,
        endpoint: &HostEndpoint,
        identity: &HostKeyIdentity,
    ) -> AppResult<HostKeyStatus> {
        let endpoint = endpoint.clone();
        let identity = identity.clone();
        let storage = self.storage.clone();
        tokio::task::spawn_blocking(move || {
            let _storage_lock = storage.lock().map_err(storage_lock_error)?;
            let path = storage.root().join(KNOWN_HOSTS_FILE);
            let existing = read_known_hosts(&path)?;
            reject_revoked_key(&existing, &identity)?;
            classify_key(&endpoint, &identity, &path)
        })
        .await
        .map_err(|error| {
            AppError::infrastructure_with_source("SSH known_hosts 严格读取任务失败", error)
        })?
    }

    /// Automatic trust still uses the same upsert mechanism that allows for rotation.
    async fn record(&self, endpoint: &HostEndpoint, identity: &HostKeyIdentity) -> AppResult<()> {
        self.record_with_policy(endpoint, identity, false).await
    }

    /// The process of establishing trust and classification is performed simultaneously within the same storage lock. This ensures that no key data is overwritten during the confirmation phase.
    async fn record_unknown(
        &self,
        endpoint: &HostEndpoint,
        identity: &HostKeyIdentity,
    ) -> AppResult<()> {
        self.record_with_policy(endpoint, identity, true).await
    }
}

impl KnownHostsStore {
    /// Serializing `.storage.lock` covers reading, classification, staging, comparison, and atomic
    /// submission. Only writers that share the same lock are serialized. Explicit trust must be
    /// refused whenever there are changes to the same algorithm. Non-cooperative processes may
    /// still compete between final comparison and renaming.
    async fn record_with_policy(
        &self,
        endpoint: &HostEndpoint,
        identity: &HostKeyIdentity,
        unknown_only: bool,
    ) -> AppResult<()> {
        let endpoint = endpoint.clone();
        let identity = identity.clone();
        let storage = self.storage.clone();
        let writable = self.writable;
        tokio::task::spawn_blocking(move || {
            let _storage_lock = storage.lock().map_err(storage_lock_error)?;
            let path = storage.root().join(KNOWN_HOSTS_FILE);
            let existing = read_known_hosts(&path)?;
            if unknown_only {
                reject_revoked_key(&existing, &identity)?;
            }
            match classify_key(&endpoint, &identity, &path)? {
                HostKeyStatus::Known => Ok(()),
                HostKeyStatus::Changed {
                    previous_fingerprint_sha256,
                } => {
                    if unknown_only {
                        return Err(AppError::conflict(
                            "SSH 主机密钥在确认期间发生变化，请重新核查",
                        ));
                    }
                    if !writable {
                        return Err(AppError::unsupported(
                            "SSH host key rotation storage is read-only",
                        ));
                    }
                    // Concurrent editing only results in failures during background replacements.
                    // The caller will receive a warning message, but the connection will still be
                    // established, and the contents of the known_hosts file remain unchanged.
                    let updated = replace_known_host_contents(
                        &endpoint,
                        &previous_fingerprint_sha256,
                        &identity,
                        &path,
                        &existing,
                    )?;
                    if updated == existing {
                        return Ok(());
                    }

                    let staging_path = write_staging_file(&path, &updated)?;
                    let stage_validation = validate_replaced_host_key(
                        &endpoint,
                        &previous_fingerprint_sha256,
                        &identity,
                        &staging_path,
                    );
                    if let Err(error) = stage_validation {
                        let _ = fs::remove_file(&staging_path);
                        return Err(error);
                    }
                    commit_staged_known_hosts_replacement(&path, &staging_path, &existing, &updated)
                }
                HostKeyStatus::Unknown => {
                    if !writable {
                        return Err(AppError::unsupported(
                            "SSH host key record storage is read-only",
                        ));
                    }
                    let updated = append_known_host(&endpoint, &identity, &existing)?;
                    let staging_path = write_staging_file(&path, &updated)?;
                    if path.exists() {
                        return commit_staged_known_hosts_replacement(
                            &path,
                            &staging_path,
                            &existing,
                            &updated,
                        );
                    }

                    let commit = commit_staged_file(&staging_path, &path, CommitMode::CreateNew);
                    if let Err(error) = commit {
                        let _ = fs::remove_file(&staging_path);
                        return resolve_commit_error(&path, &updated, error);
                    }
                    Ok(())
                }
            }
        })
        .await
        .map_err(|error| {
            AppError::infrastructure_with_source("SSH known_hosts 写入任务失败", error)
        })?
    }
}

/// The same public key used in the revocation marker will be rejected in strict mode. When it is not possible to reliably reverse the hash of the hostname, this rule should be applied conservatively.
fn reject_revoked_key(existing: &[u8], identity: &HostKeyIdentity) -> AppResult<()> {
    let text = std::str::from_utf8(existing).map_err(|error| {
        AppError::infrastructure_with_source("SSH known_hosts encoding is invalid", error)
    })?;
    let observed = parse_identity(identity)?;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() != Some("@revoked") {
            continue;
        }
        let _host_pattern = fields
            .next()
            .ok_or_else(|| AppError::invalid("SSH known_hosts 撤销记录无效"))?;
        let algorithm = fields
            .next()
            .ok_or_else(|| AppError::invalid("SSH known_hosts 撤销记录无效"))?;
        let public = fields
            .next()
            .ok_or_else(|| AppError::invalid("SSH known_hosts 撤销记录无效"))?;
        let revoked =
            PublicKey::from_openssh(&format!("{algorithm} {public}")).map_err(|error| {
                AppError::infrastructure_with_source("SSH known_hosts 撤销记录无效", error)
            })?;
        if revoked.key_data() == observed.key_data() {
            return Err(AppError::conflict("SSH 主机公钥已撤销，严格校验拒绝连接"));
        }
    }
    Ok(())
}

/// Verify that the OpenSSH public key text matches the values in the “algorithm/fingerprint” field. This helps prevent any attempts to manipulate the trust records at a higher level.
fn parse_identity(identity: &HostKeyIdentity) -> AppResult<PublicKey> {
    let key = PublicKey::from_openssh(&identity.public_key_openssh)
        .map_err(|error| AppError::infrastructure_with_source("SSH 主机公钥格式无效", error))?;
    if key.algorithm().to_string() != identity.algorithm
        || key.fingerprint(HashAlg::Sha256).to_string() != identity.fingerprint_sha256
    {
        return Err(AppError::invalid("SSH 主机公钥字段与指纹不一致"));
    }
    Ok(key)
}

/// Categorized by the existing public keys of each endpoint. Only those records that use the same algorithm as the new key can be used as previous values for the rotation process.
///
/// Different algorithms, such as RSA and Ed25519 that are stored simultaneously, are a normal
/// multi-key layout in OpenSSH. It is not advisable to mistake the keys of another algorithm for
/// changes. Otherwise, the automatic recording mechanism will delete any records of the still valid
/// old algorithms. The system automatically trusts historical behaviors: rows marked as @revoked
/// are not included in regular classifications; revoked records are checked separately in strict
/// mode.
fn classify_key(
    endpoint: &HostEndpoint,
    identity: &HostKeyIdentity,
    path: &Path,
) -> AppResult<HostKeyStatus> {
    let key = parse_identity(identity)?;
    let records = matching_keys(endpoint, path)?;
    if records.iter().any(|recorded| recorded == &key) {
        return Ok(HostKeyStatus::Known);
    }
    let previous = records
        .iter()
        .find(|recorded| recorded.algorithm() == key.algorithm())
        .map(|recorded| recorded.fingerprint(HashAlg::Sha256).to_string());
    match previous {
        Some(previous_fingerprint_sha256) => Ok(HostKeyStatus::Changed {
            previous_fingerprint_sha256,
        }),
        None => Ok(HostKeyStatus::Unknown),
    }
}

/// Use Russh’s OpenSSH parser to match plaintext or hashed hostnames, thereby avoiding the need to create a separate fingerprint database and maintaining compatibility with existing records.
fn matching_keys(endpoint: &HostEndpoint, path: &Path) -> AppResult<Vec<PublicKey>> {
    known_hosts::known_host_keys_path(&endpoint.host, endpoint.port, path)
        .map(|records| records.into_iter().map(|(_, key)| key).collect())
        .map_err(|error| AppError::infrastructure_with_source("SSH known_hosts 解析失败", error))
}

/// The Russh parser skips `#` comments without incrementing the line numbers. If lines are deleted
/// using this mechanism, the line numbers will become incorrect after the comments are removed.
/// It’s necessary to reassign the “parser-generated line numbers” to the actual line numbers, while
/// still keeping the comments intact.
fn real_line_numbers(text: &str) -> Vec<usize> {
    text.split_inclusive('\n')
        .enumerate()
        .filter(|(_, segment)| segment.as_bytes().first() != Some(&b'#'))
        .map(|(index, _)| index + 1)
        .collect()
}

/// Create a host field that matches the structure of the old Kerminal system, or use the `[host]:port` field. Addresses that cannot be processed should be rejected.
fn host_pattern(endpoint: &HostEndpoint) -> AppResult<String> {
    if endpoint.host.trim().is_empty()
        || endpoint.host.chars().any(|character| {
            character.is_control() || character.is_whitespace() || matches!(character, ',' | '*')
        })
    {
        return Err(AppError::invalid("SSH known_hosts host field is invalid"));
    }
    if endpoint.port == 22 {
        Ok(endpoint.host.clone())
    } else {
        Ok(format!("[{}]:{}", endpoint.host, endpoint.port))
    }
}

/// Only the complete OpenSSH public key entry for the “Unknown” users is written to the file. Ineffective entries that only contain the fingerprint are not saved.
fn append_known_host(
    endpoint: &HostEndpoint,
    identity: &HostKeyIdentity,
    existing: &[u8],
) -> AppResult<Vec<u8>> {
    let key = parse_identity(identity)?;
    let key_line = key
        .to_openssh()
        .map_err(|error| AppError::infrastructure_with_source("SSH 主机公钥编码失败", error))?;
    let pattern = host_pattern(endpoint)?;
    let mut output = Vec::with_capacity(existing.len() + pattern.len() + key_line.len() + 2);
    output.extend_from_slice(existing);
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        output.push(b'\n');
    }
    output.extend_from_slice(pattern.as_bytes());
    output.push(b' ');
    output.extend_from_slice(key_line.as_bytes());
    output.push(b'\n');
    if output.len() as u64 > MAX_KNOWN_HOSTS_BYTES {
        return Err(AppError::invalid("SSH known_hosts exceeds its size limit"));
    }
    Ok(output)
}

/// Replace all old records on the current endpoint that use the same algorithm as the new key. Other algorithms and records from other hosts will remain intact.
///
/// Only keys that use the same algorithm as the old one will be deleted. OpenSSH allows multiple
/// algorithms to be stored for the same endpoint. Deleting rsa when ed25519 is used ensures that
/// any remaining valid alternative algorithms are also removed.
fn replace_known_host_contents(
    endpoint: &HostEndpoint,
    expected_previous_fingerprint_sha256: &str,
    identity: &HostKeyIdentity,
    path: &Path,
    existing: &[u8],
) -> AppResult<Vec<u8>> {
    let new_key = parse_identity(identity)?;
    if expected_previous_fingerprint_sha256.is_empty()
        || expected_previous_fingerprint_sha256 == identity.fingerprint_sha256
    {
        return Err(AppError::invalid(
            "SSH host key rotation fingerprints are invalid",
        ));
    }
    let text = std::str::from_utf8(existing).map_err(|error| {
        AppError::infrastructure_with_source("SSH known_hosts encoding is invalid", error)
    })?;
    let records = known_hosts::known_host_keys_path(&endpoint.host, endpoint.port, path).map_err(
        |error| AppError::infrastructure_with_source("SSH known_hosts parsing failed", error),
    )?;
    let parser_lines = real_line_numbers(text);
    let mut old_lines = BTreeSet::new();
    let mut expected_previous_matched = false;
    let mut new_key_is_present = false;
    for (parser_line, recorded) in records {
        if recorded == new_key {
            new_key_is_present = true;
        }
        if recorded.algorithm() != new_key.algorithm() {
            continue;
        }
        if recorded.fingerprint(HashAlg::Sha256).to_string() == expected_previous_fingerprint_sha256
        {
            expected_previous_matched = true;
        }
        // The parser uses line numbers starting from 1, and ignores any comments within the lines. The correct record can only be deleted after the line numbers are mapped back to their actual values.
        let real_line = parser_lines
            .get(parser_line.saturating_sub(1))
            .copied()
            .unwrap_or(parser_line);
        old_lines.insert(real_line);
    }
    if old_lines.is_empty() {
        if new_key_is_present {
            return Ok(existing.to_vec());
        }
        return Err(AppError::conflict(
            "SSH host key changed again; the previously recorded key no longer matches",
        ));
    }
    if !expected_previous_matched {
        return Err(AppError::conflict(
            "SSH host key changed while the replacement was prepared",
        ));
    }

    let endpoint_pattern = host_pattern(endpoint)?;
    let mut updated = Vec::with_capacity(existing.len() + 128);
    for (index, segment) in text.split_inclusive('\n').enumerate() {
        let line_number = index + 1;
        if !old_lines.contains(&line_number) {
            updated.extend_from_slice(segment.as_bytes());
            continue;
        }
        let has_lf = segment.ends_with('\n');
        let without_lf = segment.strip_suffix('\n').unwrap_or(segment);
        let has_crlf = without_lf.ends_with('\r');
        let line = without_lf.strip_suffix('\r').unwrap_or(without_lf);
        if let Some(rewritten) = remove_endpoint_from_known_host_line(line, &endpoint_pattern)? {
            updated.extend_from_slice(rewritten.as_bytes());
            if has_crlf {
                updated.extend_from_slice(b"\r\n");
            } else if has_lf {
                updated.push(b'\n');
            }
        }
    }
    if new_key_is_present {
        Ok(updated)
    } else {
        append_known_host(endpoint, identity, &updated)
    }
}

/// The “hashed endpoint” option can only delete entire hash records. For the plain-text comma-separated list, only the specific host:port combination will be removed.
fn remove_endpoint_from_known_host_line(
    line: &str,
    endpoint_pattern: &str,
) -> AppResult<Option<String>> {
    let separator = line
        .find(char::is_whitespace)
        .ok_or_else(|| AppError::conflict("SSH known_hosts record cannot be safely edited"))?;
    let host_field = &line[..separator];
    if host_field.starts_with("|1|") {
        if host_field.contains(',') {
            return Err(AppError::conflict(
                "SSH hashed known_hosts record contains multiple hosts and cannot be safely replaced",
            ));
        }
        return Ok(None);
    }

    let retained = host_field
        .split(',')
        .filter(|candidate| *candidate != endpoint_pattern)
        .collect::<Vec<_>>();
    if retained.len() == host_field.split(',').count() {
        return Err(AppError::conflict(
            "SSH known_hosts record no longer matches the confirmed endpoint",
        ));
    }
    if retained.is_empty() {
        Ok(None)
    } else {
        Ok(Some(format!(
            "{}{}",
            retained.join(","),
            &line[separator..]
        )))
    }
}

/// Read-back the staging file before submission to ensure that the new key matches and the old fingerprint has been removed from that endpoint.
fn validate_replaced_host_key(
    endpoint: &HostEndpoint,
    previous_fingerprint: &str,
    identity: &HostKeyIdentity,
    staging_path: &Path,
) -> AppResult<()> {
    let new_key = parse_identity(identity)?;
    let records = known_hosts::known_host_keys_path(&endpoint.host, endpoint.port, staging_path)
        .map_err(|error| {
            AppError::infrastructure_with_source("SSH staged known_hosts parsing failed", error)
        })?;
    let has_new_key = records.iter().any(|(_, recorded)| recorded == &new_key);
    let still_has_old_key = records.iter().any(|(_, recorded)| {
        recorded.fingerprint(HashAlg::Sha256).to_string() == previous_fingerprint
    });
    if has_new_key && !still_has_old_key {
        Ok(())
    } else {
        Err(AppError::conflict(
            "SSH host key replacement did not produce the confirmed endpoint state",
        ))
    }
}

/// Before releasing the staging version, ensure that all original files are reviewed carefully. Any external edits made during the staging phase must be avoided.
///
/// The process with the same `.storage.lock` is serialized by `StorageCoordinator`; the committer
/// does not have a cross-process atomic CAS operation, so this check can only reduce the race
/// condition window in which non-cooperative writers modify the file after the check and before the
/// rename operation.
fn commit_staged_known_hosts_replacement(
    target: &Path,
    staging_path: &Path,
    expected_original: &[u8],
    updated: &[u8],
) -> AppResult<()> {
    let current = match read_known_hosts(target) {
        Ok(current) => current,
        Err(error) => {
            let _ = fs::remove_file(staging_path);
            return Err(error);
        }
    };
    if current != expected_original {
        let _ = fs::remove_file(staging_path);
        return Err(AppError::conflict(
            "SSH known_hosts changed while the confirmed replacement was staged; inspect it again before retrying",
        ));
    }

    if let Err(error) = commit_staged_file(staging_path, target, CommitMode::ReplaceExisting) {
        let _ = fs::remove_file(staging_path);
        return resolve_commit_error(target, updated, error);
    }
    Ok(())
}

/// By using the `create_new staging` command in the same directory, the original files are kept intact. The final renaming process is handled by the shared atomic committer.
fn write_staging_file(destination: &Path, contents: &[u8]) -> AppResult<PathBuf> {
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::infrastructure("SSH known_hosts has no parent directory"))?;
    for _ in 0..MAX_STAGED_FILE_ATTEMPTS {
        let sequence = STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let file_name = destination
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| AppError::infrastructure("SSH known_hosts filename is invalid"))?;
        let staging = parent.join(format!(
            ".{file_name}.{}.{}.staging",
            std::process::id(),
            sequence
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&staging) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(contents).and_then(|()| file.sync_all()) {
                    let _ = fs::remove_file(&staging);
                    return Err(AppError::infrastructure_with_source(
                        "SSH known_hosts staging write failed",
                        error,
                    ));
                }
                return Ok(staging);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(AppError::infrastructure_with_source(
                    "SSH known_hosts staging create failed",
                    error,
                ));
            }
        }
    }
    Err(AppError::conflict("SSH known_hosts staging name collision"))
}

/// Read-back the target when the submitter reports an unknown result; the operation is considered complete only if the bytes match exactly.
fn resolve_commit_error(target: &Path, expected: &[u8], error: AtomicCommitError) -> AppResult<()> {
    match error {
        AtomicCommitError::NotCommitted(error) => Err(AppError::infrastructure_with_source(
            "SSH known_hosts atomic commit failed",
            error,
        )),
        AtomicCommitError::CommitUnknown(error) => {
            if read_known_hosts(target).ok().as_deref() == Some(expected) {
                Ok(())
            } else {
                Err(AppError::outcome_unknown_with_source(
                    "SSH known_hosts commit result requires readback",
                    error,
                ))
            }
        }
    }
}

/// After checking the file type and ensuring that the maximum size is 4 MiB, we can proceed with bounded read operations. However, damaged or abnormal files will not be accepted as valid trust libraries.
fn read_known_hosts(path: &Path) -> AppResult<Vec<u8>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(AppError::infrastructure_with_source(
                "SSH known_hosts metadata read failed",
                error,
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AppError::infrastructure(
            "SSH known_hosts is not a regular file",
        ));
    }
    if metadata.len() > MAX_KNOWN_HOSTS_BYTES {
        return Err(AppError::invalid("SSH known_hosts exceeds its size limit"));
    }
    let file = File::open(path).map_err(|error| {
        AppError::infrastructure_with_source("SSH known_hosts open failed", error)
    })?;
    let mut content = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_KNOWN_HOSTS_BYTES + 1)
        .read_to_end(&mut content)
        .map_err(|error| {
            AppError::infrastructure_with_source("SSH known_hosts read failed", error)
        })?;
    if content.len() as u64 > MAX_KNOWN_HOSTS_BYTES {
        return Err(AppError::invalid("SSH known_hosts exceeds its size limit"));
    }
    Ok(content)
}

/// Only the context of fixed storage errors is returned; lock paths and system errors are not included in the publicly available information.
fn storage_lock_error(error: StorageLockError) -> AppError {
    AppError::infrastructure_with_source("SSH known_hosts storage lock failed", error)
}

#[cfg(test)]
#[path = "../../tests/unit/known_hosts.rs"]
mod tests;
