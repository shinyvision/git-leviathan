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
    // libgit2's amend rebuilds only the standard headers. Keep the original
    // extra headers (including signed merge tags) and their continuation lines.
    // A commit signature covers the old message and must be replaced or dropped.
    let mut extra = Vec::new();
    let mut keep = false;
    for line in commit
        .raw_header_bytes()
        .split(|b| *b == b'\n')
        .take_while(|line| !line.is_empty())
    {
        if !line.starts_with(b" ") {
            let name = line.split(|b| *b == b' ').next().unwrap_or_default();
            keep = !matches!(
                name,
                b"tree"
                    | b"parent"
                    | b"author"
                    | b"committer"
                    | b"encoding"
                    | b"gpgsig"
                    | b"gpgsig-sha256"
            );
        }
        if keep {
            extra.extend_from_slice(line);
            extra.push(b'\n');
        }
    }
    let replacement = if extra.is_empty() {
        replacement
    } else {
        let odb = repo
            .odb()
            .map_err(|e| wrap_git2_error("open rewritten commit", e))?;
        let amended = odb
            .read(replacement)
            .map_err(|e| wrap_git2_error("read rewritten commit", e))?;
        let bytes = amended.data();
        let boundary =
            bytes.windows(2).position(|w| w == b"\n\n").ok_or_else(|| {
                GitError::Other("rewritten commit has no header terminator".into())
            })? + 1;
        let combined = [&bytes[..boundary], &extra, &bytes[boundary..]].concat();
        odb.write(git2::ObjectType::Commit, &combined)
            .map_err(|e| wrap_git2_error("preserve commit headers", e))?
    };
    rewrite.finish(oid, replacement, vec![(oid, replacement)], "reword")
}
