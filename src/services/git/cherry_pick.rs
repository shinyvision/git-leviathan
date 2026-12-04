use super::autostash::{maybe_stash_workdir, restore_stash};
use super::helpers::{command_dir, find_commit_or, index_has_conflicts, output_mentions_conflict};
use super::process::{spawn_git_command, spawn_git_command_with_env};
use super::GitService;
use crate::services::git_error::GitError;

#[derive(Debug, Clone, Copy)]
pub(crate) enum CherryPickStatus {
    Committed,
    Conflicted,
}

pub(super) fn cherry_pick_commit(
    service: &mut GitService,
    commit_hash: &str,
    immediate_commit: bool,
) -> Result<CherryPickStatus, GitError> {
    if super::sequencer::operation_in_progress(&service.repo) {
        return Err(GitError::Other(
            "finish the current repository operation before cherry-picking".into(),
        ));
    }
    let oid = git2::Oid::from_str(commit_hash)
        .map_err(|e| GitError::Other(format!("invalid commit hash '{}': {}", commit_hash, e)))?;
    let _ = find_commit_or(&service.repo, oid)?;

    if !service.repo.head().is_ok_and(|h| h.is_branch()) {
        return Err(GitError::Other(
            "cannot cherry-pick with a detached HEAD".to_string(),
        ));
    }

    let repo_dir = command_dir(&service.repo)?;

    let baseline = (!immediate_commit)
        .then(|| super::sequencer::InPlaceBaseline::capture(service))
        .transpose()?;
    let created_stash = if immediate_commit {
        maybe_stash_workdir(service, "before cherry-pick")?
    } else {
        None
    };

    // git2 has no first-class cherry-pick path that matches CLI behaviour for
    // merge conflicts, so shell out. The CLI writes proper MERGE_MSG / CHERRY_PICK_HEAD.
    let mut args: Vec<&str> = vec!["cherry-pick"];
    if !immediate_commit {
        args.push("-n");
    }
    args.push(commit_hash);

    let output = spawn_git_command_with_env(
        &repo_dir,
        &args,
        "cherry-pick",
        &[
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_EDITOR", "true"),
            ("GIT_SEQUENCE_EDITOR", "true"),
        ],
    )?;

    if !output.status.success() {
        if index_has_conflicts(&service.repo) || cherry_pick_mentions_conflict(&output) {
            if let Some(baseline) = baseline {
                baseline.pause(service, "cherry-pick")?;
            }
            super::sequencer::remember_stash(service, "cherry-pick", created_stash);
            return Ok(CherryPickStatus::Conflicted);
        }

        let _ = spawn_git_command(
            &repo_dir,
            &["cherry-pick", "--abort"],
            "cherry-pick --abort",
        );
        if immediate_commit {
            restore_stash(service, created_stash, "cherry-pick abort");
        }
        return Err(GitError::Other(format!(
            "cherry-pick failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    if immediate_commit {
        restore_stash(service, created_stash, "cherry-pick");
    }

    Ok(CherryPickStatus::Committed)
}

/// Cherry-pick can leave the index conflict-free yet still report a conflict
/// that needs resolution (e.g. `-n` with content conflicts), so extend the
/// shared `CONFLICT` check with cherry-pick's own phrasing.
fn cherry_pick_mentions_conflict(output: &std::process::Output) -> bool {
    output_mentions_conflict(output)
        || String::from_utf8_lossy(&output.stdout).contains("after resolving the conflicts")
        || String::from_utf8_lossy(&output.stderr).contains("after resolving the conflicts")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::{
        checkout_branch_for_setup, commit_all, configure_test_signature, create_branch,
        init_test_repo, write_file,
    };
    use std::fs;

    #[test]
    fn resolving_a_cherry_pick_to_ours_keeps_it_available_to_skip() {
        use crate::{core::WorkingTreeOperation, services::git::SequencerAction};
        let (temp, repo) = init_test_repo("pick_no_changes");
        configure_test_signature(&repo);
        let branch = repo.head().unwrap().shorthand().unwrap().to_owned();
        create_branch(&repo, "topic");
        checkout_branch_for_setup(&repo, "topic");
        write_file(&temp.path, "tracked.txt", "topic\n");
        let picked = commit_all(&repo, "topic");
        checkout_branch_for_setup(&repo, &branch);
        write_file(&temp.path, "tracked.txt", "ours\n");
        let before = commit_all(&repo, "ours");
        write_file(&temp.path, "draft", "local work");
        let mut service = GitService::open(temp.path_str()).unwrap();
        assert!(matches!(
            cherry_pick_commit(&mut service, &picked.to_string(), true).unwrap(),
            CherryPickStatus::Conflicted
        ));
        drop(service);
        assert!(!temp.path.join("draft").exists());
        let mut service = GitService::open(temp.path_str()).unwrap();
        let conflict = service.load_conflict_resolution("tracked.txt").unwrap();
        service
            .save_conflict_resolution("tracked.txt", "ours\n", conflict.source_hash)
            .unwrap();
        let dirty = service.load_dirty_snapshot().unwrap();
        assert_eq!(dirty.operation, WorkingTreeOperation::CherryPick);
        assert!(!dirty.has_changes());
        assert!(service
            .resume_sequencer(WorkingTreeOperation::Rebase, SequencerAction::Skip)
            .is_err());
        service
            .resume_sequencer(WorkingTreeOperation::CherryPick, SequencerAction::Skip)
            .unwrap();
        assert_eq!(
            std::fs::read(temp.path.join("draft")).unwrap(),
            b"local work"
        );
        assert!(super::super::stashes::load_stashes(&service).is_empty());
        assert_eq!(repo.state(), git2::RepositoryState::Clean);
        assert_eq!(repo.head().unwrap().target(), Some(before));
    }

    #[test]
    fn cherry_pick_conflict_leaves_hunks_for_resolution() {
        let (temp, repo) = init_test_repo("cherry_pick_conflict");
        configure_test_signature(&repo);
        let base_branch = repo
            .head()
            .unwrap()
            .shorthand()
            .expect("head should be a branch")
            .to_string();

        create_branch(&repo, "feature/conflict");
        checkout_branch_for_setup(&repo, "feature/conflict");
        write_file(&temp.path, "tracked.txt", "feature\n");
        let picked = commit_all(&repo, "feature change");

        checkout_branch_for_setup(&repo, &base_branch);
        write_file(&temp.path, "tracked.txt", "main\n");
        commit_all(&repo, "main change");

        let mut service = GitService::open(temp.path_str()).expect("open service");
        let status =
            cherry_pick_commit(&mut service, &picked.to_string(), false).expect("cherry-pick");

        assert!(matches!(status, CherryPickStatus::Conflicted));
        let mut index = repo.index().unwrap();
        index.read(true).unwrap();
        assert!(index.has_conflicts());
        let conflicted = fs::read_to_string(temp.path.join("tracked.txt")).unwrap();
        assert!(conflicted.contains("<<<<<<<"));
    }
}
