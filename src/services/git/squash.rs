use super::helpers::{find_commit_or, wrap_git2_error};
use super::rewrite::BranchRewrite;
use super::GitService;
use crate::services::GitError;

pub(super) fn squash_commits(
    service: &mut GitService,
    hashes: Vec<String>,
    source: &super::RewriteSource,
) -> Result<(), GitError> {
    if hashes.len() < 2 {
        return Err(GitError::Other("need at least 2 commits to squash".into()));
    }
    let repo = &service.repo;
    let ids = hashes
        .iter()
        .map(|h| git2::Oid::from_str(h).map_err(|e| wrap_git2_error("parse commit id", e)))
        .collect::<Result<Vec<_>, _>>()?;
    let rewrite = BranchRewrite::start(repo, ids[0], source)?;
    let commits = ids
        .iter()
        .map(|id| rewrite.commit(*id))
        .collect::<Result<Vec<_>, _>>()?;
    let newest = &commits[0];
    for (commit, previous) in commits.iter().zip(ids.iter().skip(1)) {
        if commit.parent_id(0).ok() != Some(*previous) {
            return Err(GitError::Other(
                "select contiguous commits on the current branch".into(),
            ));
        }
    }

    // Retain external parents in first-parent order if the range includes merges.
    let selected: std::collections::HashSet<_> = ids.iter().copied().collect();
    let mut parents = Vec::new();
    for commit in commits.iter().rev() {
        for parent in commit.parent_ids() {
            if !selected.contains(&parent)
                && !parents.iter().any(|p: &git2::Commit| p.id() == parent)
            {
                parents.push(find_commit_or(repo, parent)?);
            }
        }
    }
    let tree = newest
        .tree()
        .map_err(|e| wrap_git2_error("read squash tree", e))?;
    // As in an interactive squash, the oldest selected commit supplies the
    // author and author date, while the person squashing is the committer.
    let oldest = commits.last().expect("at least two selected commits");
    let author = super::rewrite::utf8_identity(oldest, oldest.author())?;
    let committer = repo
        .signature()
        .map_err(|e| wrap_git2_error("read git committer identity", e))?;
    let squashed = repo
        .commit(
            None,
            &author,
            &committer,
            &format_squash_message(&commits),
            &tree,
            &parents.iter().collect::<Vec<_>>(),
        )
        .map_err(|e| wrap_git2_error("create squash commit", e))?;
    let rewritten = ids.iter().rev().map(|id| (*id, squashed)).collect();
    rewrite.finish(ids[0], squashed, rewritten, "squash")
}

fn format_squash_message(commits: &[git2::Commit]) -> String {
    const MAX_LINES: usize = 5;
    let mut lines: Vec<_> = commits
        .iter()
        .take(MAX_LINES)
        .map(super::helpers::commit_summary)
        .collect();
    if commits.len() > MAX_LINES {
        lines.push(format!(
            "Squashed {} more commits",
            commits.len() - MAX_LINES
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::super::GitService;
    use crate::services::test_support::{
        commit_all, configure_test_signature, init_test_repo, write_file,
    };
    use std::fs;

    #[test]
    fn squash_preserves_the_oldest_authors_identity_and_date() {
        let (temp, repo) = init_test_repo("squash_author");
        configure_test_signature(&repo);
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        let mut bytes =
            format!("tree {}\nparent {}\nauthor ", head.tree_id(), head.id()).into_bytes();
        bytes.extend_from_slice(b"Fr\xe9d\xe9ric <first@example.invalid> 1700000000 +0230\ncommitter Editor <editor@example.invalid> 1700000123 +0000\nencoding ISO-8859-1\n\nFirst\n");
        let first = repo
            .odb()
            .unwrap()
            .write(git2::ObjectType::Commit, &bytes)
            .unwrap();
        repo.head()
            .unwrap()
            .set_target(first, "oldest author")
            .unwrap();
        let second = commit_all(&repo, "Second");
        let mut service = GitService::open(temp.path_str()).unwrap();
        service
            .squash_commits(
                vec![second.to_string(), first.to_string()],
                &service.rewrite_source(),
            )
            .unwrap();
        let result = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(result.author().name(), Some("Frédéric"));
        assert_eq!(result.author().email(), Some("first@example.invalid"));
        assert_eq!(result.author().when().seconds(), 1700000000);
        assert_eq!(result.author().when().offset_minutes(), 150);
        assert_eq!(result.committer().name(), repo.signature().unwrap().name());
    }

    #[test]
    fn squash_with_deleted_file_removes_it_from_workdir() {
        // Regression: squashing a range whose commits delete a file used to
        // leave that file on disk as untracked, re-adding it into WIP.
        let (temp, repo) = init_test_repo("squash_delete");
        configure_test_signature(&repo);

        // base commit (from init_test_repo) contains tracked.txt.
        // Commit A: add doomed.txt
        write_file(&temp.path, "doomed.txt", "bye\n");
        let a = commit_all(&repo, "A: add doomed");
        // Commit B: delete doomed.txt
        fs::remove_file(temp.path.join("doomed.txt")).expect("remove doomed");
        let b = commit_all(&repo, "B: delete doomed");

        let mut service = GitService::open(temp.path_str()).expect("open service");
        service
            .squash_commits(
                vec![b.to_string(), a.to_string()],
                &service.rewrite_source(),
            )
            .expect("squash should succeed");

        assert!(
            !temp.path.join("doomed.txt").exists(),
            "deleted file must not resurface in workdir after squash",
        );

        let mut status_opts = git2::StatusOptions::new();
        status_opts.include_untracked(true);
        let statuses = repo
            .statuses(Some(&mut status_opts))
            .expect("read statuses");
        assert!(
            statuses.iter().all(|e| e.status() == git2::Status::CURRENT),
            "workdir must be clean after squash; got {:?}",
            statuses
                .iter()
                .map(|e| (e.path().map(str::to_string), e.status()))
                .collect::<Vec<_>>(),
        );
    }
}
