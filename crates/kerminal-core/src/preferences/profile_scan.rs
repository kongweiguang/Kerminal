//! When performing an explicit scan of the Shell system, only new templates will be added. It is possible that existing configurations may be overwritten as a result. Please refer to the recommendations before proceeding.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, HashSet};

use tokio_util::sync::CancellationToken;

use super::{ProfileDraft, ProfileService, VersionedProfile};
use crate::{AppError, AppResult, local_shells::LocalShellCandidate};

/// Users should verify the original version used for the setup with the recommended settings, and avoid writing directly from the scanned file.
#[derive(Clone, Debug)]
pub struct ProfileScanConflict {
    current: VersionedProfile,
    suggested: ProfileDraft,
}

impl ProfileScanConflict {
    /// The version seen by the user should be retained. During confirmation, it is necessary to submit the file using the same revision.
    /// @author kongweiguang
    pub fn current(&self) -> &VersionedProfile {
        &self.current
    }

    /// Only the startup program and parameters are replaced. Default values, names, and other user-configured settings remain unchanged from the original template.
    /// @author kongweiguang
    pub fn suggested(&self) -> &ProfileDraft {
        &self.suggested
    }
}

/// Each new template is submitted separately. Even if there are subsequent failures, the number of newly added templates still remains visible.
#[derive(Debug, Default)]
pub struct ProfileScanReport {
    added: usize,
    skipped: usize,
    conflicts: Vec<ProfileScanConflict>,
    stopped: Option<AppError>,
}

impl ProfileScanReport {
    /// Count the actual number of successful responses received. Candidate or unknown results will not be counted as saved.
    /// @author kongweiguang
    pub fn added(&self) -> usize {
        self.added
    }

    /// The report cannot find any unambiguous candidates for matching or lossless representation. This is to help users understand why no automatic additions were made.
    /// @author kongweiguang
    pub fn skipped(&self) -> usize {
        self.skipped
    }

    /// Returns pending confirmation items and the interruption reason to the caller to avoid implicit overwrites or retries.
    /// @author kongweiguang
    pub fn into_review(self) -> (Vec<ProfileScanConflict>, Option<AppError>) {
        (self.conflicts, self.stopped)
    }
}

impl ProfileService {
    /// Read the current directory again and then append it. For each item, a CAS is created. If it fails or is canceled, no retrying is performed, and no further entries are written.
    /// @author kongweiguang
    pub async fn rescan_system_profiles(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<ProfileScanReport> {
        let candidates = self.discover_local_shells(cancellation.clone()).await?;
        let profiles = self.list_profiles().await?;
        let (new_profiles, mut report) = plan_scan(&candidates, &profiles);
        for draft in new_profiles {
            if cancellation.is_cancelled() {
                report.stopped = Some(AppError::cancelled("已取消系统 Shell 扫描"));
                break;
            }
            match self.save_profile(draft, None).await {
                Ok(_) => report.added += 1,
                Err(error) => {
                    report.stopped = Some(error);
                    break;
                }
            }
        }
        Ok(report)
    }
}

/// The ID is used as the priority criterion for identification of templates. Customized templates are determined based on their startup settings or names. No assumptions are made in case of ambiguity.
/// @author kongweiguang
fn plan_scan(
    candidates: &[LocalShellCandidate],
    profiles: &[VersionedProfile],
) -> (Vec<ProfileDraft>, ProfileScanReport) {
    let mut report = ProfileScanReport::default();
    let mut new_profiles: Vec<ProfileDraft> = Vec::new();
    let ids = candidates
        .iter()
        .map(LocalShellCandidate::standard_profile_id)
        .collect::<HashSet<_>>();
    let mut sort_order = profiles
        .iter()
        .map(|row| row.profile.sort_order)
        .max()
        .unwrap_or(-1);
    for candidate in candidates {
        let Some(shell) = candidate.program().to_str() else {
            report.skipped += 1;
            continue;
        };
        let Some(args) = candidate
            .args()
            .iter()
            .map(|arg| arg.to_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
        else {
            report.skipped += 1;
            continue;
        };
        let id = candidate.standard_profile_id();
        let name = candidate.display_name();
        let same_launch = |profile_shell: &str, profile_args: &[String]| {
            programs_match(profile_shell, shell) && profile_args == args
        };
        let stable = profiles.iter().find(|row| row.profile.id == id);
        let mut named = profiles
            .iter()
            .filter(|row| names_match(&row.profile.name, name));
        let matching = if stable.is_some() {
            stable
        } else if profiles
            .iter()
            .any(|row| same_launch(&row.profile.shell, &row.profile.args))
        {
            continue;
        } else {
            let first = named.next();
            if named.next().is_some() || first.is_some_and(|row| ids.contains(&row.profile.id)) {
                report.skipped += 1;
                continue;
            }
            first
        };
        if let Some(row) = matching {
            if !same_launch(&row.profile.shell, &row.profile.args) {
                report.conflicts.push(ProfileScanConflict {
                    current: row.clone(),
                    suggested: ProfileDraft {
                        id: Some(row.profile.id.clone()),
                        name: row.profile.name.clone(),
                        shell: shell.to_owned(),
                        args,
                        cwd: row.profile.cwd.clone(),
                        env: row.profile.env.clone(),
                        sidebar_group_id: None,
                        sort_order: row.profile.sort_order,
                    },
                });
            }
            continue;
        }
        if new_profiles
            .iter()
            .any(|draft| same_launch(&draft.shell, &draft.args))
        {
            continue;
        }
        if new_profiles
            .iter()
            .any(|draft| names_match(&draft.name, name))
        {
            report.skipped += 1;
            continue;
        }
        sort_order = sort_order.saturating_add(1);
        new_profiles.push(ProfileDraft {
            id: Some(id),
            name: name.to_owned(),
            shell: shell.to_owned(),
            args,
            cwd: None,
            env: BTreeMap::new(),
            sidebar_group_id: None,
            sort_order,
        });
    }
    (new_profiles, report)
}

/// The name serves as a clue to potential conflicts. Ignoring differences in case and spacing helps prevent the creation of items with the same name.
/// @author kongweiguang
fn names_match(left: &str, right: &str) -> bool {
    left.trim().to_lowercase() == right.trim().to_lowercase()
}

/// Windows accepts both delimiter types and treats path casing differently. Other platforms only match the original path, without attempting to infer command aliases.
/// @author kongweiguang
fn programs_match(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.replace('/', "\\")
            .eq_ignore_ascii_case(&right.replace('/', "\\"))
    } else {
        left == right
    }
}

#[cfg(test)]
#[path = "../../tests/unit/profile_scan.rs"]
mod tests;
