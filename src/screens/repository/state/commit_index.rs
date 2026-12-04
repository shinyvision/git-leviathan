//! Hash → commit-index lookups.
//!
//! Computed from `RepositorySnapshot`. The index is intentionally stateless:
//! methods take the current commits/presentations slices and return the
//! matching position. Keeps the lookup logic collected in one place without
//! owning a duplicate copy of the data.

use crate::core::{Commit, CommitKind};

pub(in crate::screens::repository) struct CommitIndex;

impl CommitIndex {
    pub(in crate::screens::repository) fn index_for_hash(
        commits: &[Commit],
        hash: &str,
    ) -> Option<usize> {
        commits.iter().position(|commit| commit.hash == hash)
    }

    pub(in crate::screens::repository) fn commit_hash(
        commits: &[Commit],
        idx: usize,
    ) -> Option<String> {
        commits
            .get(idx)
            .filter(|commit| matches!(commit.kind, CommitKind::Commit | CommitKind::Stash))
            .map(|commit| commit.hash.clone())
    }
}
