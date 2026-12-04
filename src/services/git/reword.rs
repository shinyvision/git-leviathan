use super::helpers::{find_commit_or, wrap_git2_error};
use super::rewrite::BranchRewrite;
use super::GitService;
use crate::services::GitError;

pub(super) fn reword_commit(
    service: &mut GitService,
    hash: &str,
    message: &str,
) -> Result<(), GitError> {
    let oid = git2::Oid::from_str(hash).map_err(|e| wrap_git2_error("parse commit id", e))?;
    let repo = &service.repo;
    let rewrite = BranchRewrite::start(repo, oid)?;
    let commit = find_commit_or(repo, oid)?;
    let committer = repo
        .signature()
        .unwrap_or_else(|_| commit.committer().to_owned());
    let replacement = commit
        .amend(
            None,
            None,
            Some(&committer),
            Some("UTF-8"),
            Some(message),
            None,
        )
        .map_err(|e| wrap_git2_error("rewrite commit message", e))?;
    rewrite.finish(oid, replacement, vec![(oid, replacement)], "reword")
}
