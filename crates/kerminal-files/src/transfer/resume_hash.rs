//! In-process resume hash state, caching only single-file checkpoints that have already been synchronized.
//!
//! @author kongweiguang

use std::{collections::HashMap, sync::Mutex};

use kerminal_application::transfers::TransferCheckpoint;
use kerminal_domain::files::FileEndpoint;
use sha2::{Digest, Sha256};

use super::{StagingArtifact, sha256_hex};

const MAX_RESUME_HASHES: usize = 8192;

#[derive(Default)]
pub(super) struct ResumeHashCache {
    entries: Mutex<ResumeHashEntries>,
}

#[derive(Default)]
struct ResumeHashEntries {
    next_sequence: u64,
    by_staging: HashMap<FileEndpoint, ResumeHashEntry>,
}

struct ResumeHashEntry {
    source: FileEndpoint,
    checkpoint: TransferCheckpoint,
    hasher: Sha256,
    sequence: u64,
}

impl ResumeHashCache {
    /// Only the latest sync point is kept per staging entry; when capacity is exhausted the oldest record is evicted and later calls retry from scratch.
    ///
    /// @author kongweiguang
    pub(super) fn insert(
        &self,
        source: &FileEndpoint,
        checkpoint: &TransferCheckpoint,
        hasher: &Sha256,
    ) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !entries
            .by_staging
            .contains_key(&checkpoint.staging_destination)
            && entries.by_staging.len() >= MAX_RESUME_HASHES
            && let Some(oldest) = entries
                .by_staging
                .iter()
                .min_by_key(|(_, entry)| entry.sequence)
                .map(|(key, _)| key.clone())
        {
            entries.by_staging.remove(&oldest);
        }
        let sequence = entries.next_sequence;
        entries.next_sequence = entries.next_sequence.saturating_add(1);
        entries.by_staging.insert(
            checkpoint.staging_destination.clone(),
            ResumeHashEntry {
                source: source.clone(),
                checkpoint: checkpoint.clone(),
                hasher: hasher.clone(),
                sequence,
            },
        );
    }

    /// The canonical source, the full resume offset, and the hash state must all match; a data stream must not be restored from the staging token alone.
    ///
    /// @author kongweiguang
    pub(super) fn get(
        &self,
        source: &FileEndpoint,
        checkpoint: &TransferCheckpoint,
    ) -> Option<Sha256> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = entries.by_staging.get(&checkpoint.staging_destination)?;
        (entry.source == *source
            && entry.checkpoint == *checkpoint
            && sha256_hex(entry.hasher.clone().finalize().as_slice())
                == checkpoint.confirmed_prefix_sha256)
            .then(|| entry.hasher.clone())
    }

    /// Only reclaims state registered by the current owner; the returned resume offset must exactly match the cached one to be usable.
    ///
    /// @author kongweiguang
    pub(super) fn finish_attempt(
        &self,
        artifacts: &[StagingArtifact],
        original: Option<&TransferCheckpoint>,
        retained: Option<&TransferCheckpoint>,
    ) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.by_staging.retain(|_, entry| {
            let belongs_to_attempt = artifacts.iter().any(|artifact| {
                artifact.endpoint == entry.checkpoint.staging_destination
                    && artifact.owner == entry.checkpoint.staging_owner
                    && artifact.token == entry.checkpoint.staging_token
            }) || original
                .is_some_and(|checkpoint| checkpoint == &entry.checkpoint);
            !belongs_to_attempt
                || retained.is_some_and(|checkpoint| checkpoint == &entry.checkpoint)
        });
    }
}
