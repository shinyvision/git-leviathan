use super::autostash::{apply_autostash, maybe_stash_workdir};
use super::helpers::{
    command_dir, find_commit_or, index_has_conflicts, output_mentions_conflict,
    process_output_detail,
};
use super::process::spawn_git_command;
use super::stashes::StashApplyStatus;
use super::GitService;
use crate::services::git_error::GitError;

#[derive(Debug, Clone, Copy)]
pub(crate) enum RevertStatus {
    Committed,
    Applied,
    RevertConflicted,
    StashRestoreConflicted,
}

pub(super) fn revert_commit(
    service: &mut GitService,
    commit_hash: &str,
    immediate_commit: bool,
) -> Result<RevertStatus, GitError> {
    if super::sequencer::operation_in_progress(&service.repo) {
        return Err(GitError::Other(
            "finish the current repository operation before reverting".to_string(),
        ));
    }

    let oid = git2::Oid::from_str(commit_hash)
        .map_err(|e| GitError::Other(format!("invalid commit hash '{}': {}", commit_hash, e)))?;
    let commit = find_commit_or(&service.repo, oid)?;
    let message = revert_commit_message(&super::helpers::commit_summary(&commit), &oid.to_string());
    drop(commit);

    if !service.repo.head().is_ok_and(|h| h.is_branch()) {
        return Err(GitError::Other(
            "cannot revert with a detached HEAD".to_string(),
        ));
    }
    let repo_dir = command_dir(&service.repo)?;
    if immediate_commit {
        revert_and_commit(service, &repo_dir, commit_hash, &message)
    } else {
        revert_in_place(service, &repo_dir, commit_hash)
    }
}

fn revert_and_commit(
    service: &mut GitService,
    repo_dir: &str,
    commit_hash: &str,
    message: &str,
) -> Result<RevertStatus, GitError> {
    let created_stash = maybe_stash_workdir(service, "before revert")?;

    let revert = spawn_git_command(repo_dir, &["revert", "--no-commit", commit_hash], "revert")?;
    if !revert.status.success() {
        if index_has_conflicts(&service.repo) {
            super::sequencer::remember_stash(service, "revert", created_stash);
            return Ok(RevertStatus::RevertConflicted);
        }
        restore_stash_after_failed_revert(service, repo_dir, created_stash);
        return Err(GitError::Other(format!(
            "revert failed: {}",
            process_output_detail(&revert)
        )));
    }

    let commit = spawn_git_command(repo_dir, &["commit", "-m", message], "commit revert")?;
    if !commit.status.success() {
        restore_stash_after_failed_revert(service, repo_dir, created_stash);
        return Err(GitError::Other(format!(
            "commit revert failed: {}",
            process_output_detail(&commit)
        )));
    }

    if let Some(stash) = created_stash {
        if matches!(
            apply_autostash(service, repo_dir, stash)?,
            StashApplyStatus::Conflicted
        ) {
            return Ok(RevertStatus::StashRestoreConflicted);
        }
    }

    Ok(RevertStatus::Committed)
}

fn revert_in_place(
    service: &mut GitService,
    repo_dir: &str,
    commit_hash: &str,
) -> Result<RevertStatus, GitError> {
    let baseline = super::sequencer::InPlaceBaseline::capture(service)?;
    let output = spawn_git_command(repo_dir, &["revert", "--no-commit", commit_hash], "revert")?;
    if output.status.success() {
        // A successful --no-commit revert can leave REVERT_HEAD in place.
        // Keep the baseline for the same Continue/Skip/Abort actions as a
        // resolved conflict, including when the repository is reopened.
        if service.repo.path().join("REVERT_HEAD").exists() {
            baseline.pause(service, "revert")?;
        }
        return Ok(RevertStatus::Applied);
    }

    if index_has_conflicts(&service.repo) || output_mentions_conflict(&output) {
        baseline.pause(service, "revert")?;
        return Ok(RevertStatus::RevertConflicted);
    }

    if revert_blocked_by_working_changes(&output) {
        abort_revert(repo_dir);
        return Err(GitError::Other(
            "commit cannot be reverted in-place due to working changes".to_string(),
        ));
    }

    abort_revert(repo_dir);
    Err(GitError::Other(format!(
        "revert failed: {}",
        process_output_detail(&output)
    )))
}

fn restore_stash_after_failed_revert(
    service: &GitService,
    repo_dir: &str,
    created_stash: Option<git2::Oid>,
) {
    let Some(stash) = created_stash else { return };
    if index_has_conflicts(&service.repo) {
        return;
    }
    if super::working_tree::discard_tracked_changes(service).is_ok() {
        let _ = apply_autostash(service, repo_dir, stash);
    }
}

fn abort_revert(repo_dir: &str) {
    let _ = spawn_git_command(repo_dir, &["revert", "--abort"], "revert --abort");
}

fn revert_commit_message(summary: &str, full_sha: &str) -> String {
    format!("Revert \"{}\"\n\nThis reverts commit {}", summary, full_sha)
}

fn revert_blocked_by_working_changes(output: &std::process::Output) -> bool {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    stdout.contains("local changes would be overwritten")
        || stderr.contains("local changes would be overwritten")
        || stdout.contains("Your local changes")
        || stderr.contains("Your local changes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::{
        commit_all, configure_test_signature, init_test_repo, write_file,
    };
    use std::fs;

    #[test]
    fn immediate_revert_uses_exact_message_and_restores_stash() {
        let (temp, repo) = init_test_repo("revert_immediate");
        configure_test_signature(&repo);

        write_file(&temp.path, "tracked.txt", "base\nfeature\n");
        let original = commit_all(&repo, "Add feature\n\nbody");
        write_file(&temp.path, "notes.txt", "local\n");
        write_file(&temp.path, "staged.txt", "staged\n");
        let mut index = repo.index().expect("open index");
        index
            .add_path(std::path::Path::new("staged.txt"))
            .expect("stage test file");
        index.write().expect("write index");

        let mut service = GitService::open(temp.path_str()).expect("open service");
        let status = revert_commit(&mut service, &original.to_string(), true).expect("revert");

        assert!(matches!(status, RevertStatus::Committed));
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            head.message().unwrap().trim_end_matches('\n'),
            format!("Revert \"Add feature\"\n\nThis reverts commit {}", original)
        );
        assert_eq!(
            fs::read_to_string(temp.path.join("tracked.txt")).unwrap(),
            "base\n"
        );
        assert_eq!(
            fs::read_to_string(temp.path.join("notes.txt")).unwrap(),
            "local\n"
        );
        assert_eq!(
            fs::read_to_string(temp.path.join("staged.txt")).unwrap(),
            "staged\n"
        );
    }

    #[test]
    fn abort_in_place_revert_restores_only_changes_to_the_effective_head_tree() {
        let (temp, repo) = init_test_repo("revert_replacement");
        configure_test_signature(&repo);
        write_file(&temp.path, "tracked.txt", "target");
        let target = commit_all(&repo, "target");
        write_file(&temp.path, "other", "old");
        let original = commit_all(&repo, "original");
        let git = |args: &[&str]| {
            let out = spawn_git_command(temp.path_str(), args, "fixture").unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        };
        write_file(&temp.path, "other", "replacement");
        git(&["commit", "-qam", "replacement", "--amend"]);
        let effective = repo.head().unwrap().target().unwrap();
        git(&["reset", "--hard", &original.to_string()]);
        git(&["replace", &original.to_string(), &effective.to_string()]);
        git(&["reset", "--hard", "HEAD"]);
        let mut service = GitService::open(temp.path_str()).unwrap();
        revert_commit(&mut service, &target.to_string(), false).unwrap();
        service
            .resume_sequencer(
                crate::core::WorkingTreeOperation::Revert,
                super::super::SequencerAction::Abort,
            )
            .unwrap();
        assert!(git(&["status", "--porcelain"]).is_empty());
        assert_eq!(git(&["show", ":other"]), b"replacement");
        assert_eq!(
            std::fs::read(temp.path.join("other")).unwrap(),
            b"replacement"
        );
    }

    #[test]
    fn finishing_a_clean_in_place_revert_keeps_independent_drafts_and_head() {
        use super::super::SequencerAction;
        for action in [
            SequencerAction::Abort,
            SequencerAction::Skip,
            SequencerAction::Continue,
        ] {
            let (temp, repo) = init_test_repo("in_place_revert_with_draft");
            configure_test_signature(&repo);
            write_file(&temp.path, "tracked.txt", "feature\n");
            let head = commit_all(&repo, "feature");
            let mut service = GitService::open(temp.path_str()).unwrap();
            write_file(&temp.path, "draft", "staged");
            service.stage_file("draft").unwrap();
            write_file(&temp.path, "draft", "worktree");
            assert!(matches!(
                revert_commit(&mut service, &head.to_string(), false).unwrap(),
                RevertStatus::Applied
            ));
            drop(service);
            let mut service = GitService::open(temp.path_str()).unwrap();
            service
                .resume_sequencer(crate::core::WorkingTreeOperation::Revert, action)
                .unwrap();
            assert_eq!(repo.state(), git2::RepositoryState::Clean);
            assert_eq!(repo.head().unwrap().target(), Some(head));
            let out =
                spawn_git_command(temp.path_str(), &["show", ":draft"], "staged draft").unwrap();
            assert_eq!(out.stdout, b"staged");
            assert_eq!(fs::read(temp.path.join("draft")).unwrap(), b"worktree");
            let expected = if action == SequencerAction::Continue {
                "base\n"
            } else {
                "feature\n"
            };
            assert_eq!(
                fs::read_to_string(temp.path.join("tracked.txt")).unwrap(),
                expected
            );
            assert!(super::super::stashes::load_stashes(&service).is_empty());
        }
    }

    #[test]
    fn in_place_revert_conflict_leaves_hunks_for_resolution() {
        let (temp, repo) = init_test_repo("revert_in_place_conflict");
        configure_test_signature(&repo);

        write_file(&temp.path, "tracked.txt", "from-a\n");
        let original = commit_all(&repo, "A");
        write_file(&temp.path, "tracked.txt", "from-b\n");
        commit_all(&repo, "B");

        let mut service = GitService::open(temp.path_str()).expect("open service");
        let status = revert_commit(&mut service, &original.to_string(), false).expect("revert");

        assert!(matches!(status, RevertStatus::RevertConflicted));
        let mut index = repo.index().unwrap();
        index.read(true).unwrap();
        assert!(index.has_conflicts());
        let conflicted = fs::read_to_string(temp.path.join("tracked.txt")).unwrap();
        assert!(conflicted.contains("<<<<<<<"));
        let before = repo.head().unwrap().target();
        let data = service.load_conflict_resolution("tracked.txt").unwrap();
        service
            .save_conflict_resolution("tracked.txt", "resolved\n", data.source_hash)
            .unwrap();
        service
            .resume_sequencer(
                crate::core::WorkingTreeOperation::Revert,
                super::super::SequencerAction::Continue,
            )
            .unwrap();
        assert_eq!(repo.state(), git2::RepositoryState::Clean);
        assert_eq!(repo.head().unwrap().target(), before);
        assert_eq!(service.load_dirty_snapshot().unwrap().staged_files.len(), 1);
    }

    #[test]
    fn aborting_a_paused_revert_restores_only_its_own_stash_after_reopening() {
        let (temp, repo) = init_test_repo("revert_abort_stash");
        configure_test_signature(&repo);
        write_file(&temp.path, "tracked.txt", "change A\n");
        let target = commit_all(&repo, "A");
        write_file(&temp.path, "tracked.txt", "change B\n");
        let before = commit_all(&repo, "B");
        let mut service = GitService::open(temp.path_str()).unwrap();
        write_file(&temp.path, "draft", "local draft");
        assert!(matches!(
            revert_commit(&mut service, &target.to_string(), true).unwrap(),
            RevertStatus::RevertConflicted
        ));
        drop(service);
        assert!(!temp.path.join("draft").exists());
        let mut service = GitService::open(temp.path_str()).unwrap();
        service
            .resume_sequencer(
                crate::core::WorkingTreeOperation::Revert,
                super::super::SequencerAction::Abort,
            )
            .unwrap();
        assert_eq!(repo.head().unwrap().target(), Some(before));
        assert_eq!(fs::read(temp.path.join("draft")).unwrap(), b"local draft");
        assert!(super::super::stashes::load_stashes(&service).is_empty());
    }

    #[test]
    fn immediate_revert_keeps_pop_conflict_for_resolution() {
        let (temp, repo) = init_test_repo("revert_pop_conflict");
        configure_test_signature(&repo);

        write_file(&temp.path, "tracked.txt", "feature\n");
        let original = commit_all(&repo, "Feature");
        write_file(&temp.path, "tracked.txt", "local\n");

        let mut service = GitService::open(temp.path_str()).expect("open service");
        let status = revert_commit(&mut service, &original.to_string(), true).expect("revert");

        assert!(matches!(status, RevertStatus::StashRestoreConflicted));
        let mut index = repo.index().unwrap();
        index.read(true).unwrap();
        assert!(index.has_conflicts());
        let conflicted = fs::read_to_string(temp.path.join("tracked.txt")).unwrap();
        assert!(conflicted.contains("<<<<<<<"));
    }
    #[test]
    fn abort_stage_only_pick_and_revert_preserves_unrelated_staged_and_working_edits() {
        use crate::core::WorkingTreeOperation;
        for operation in [
            WorkingTreeOperation::CherryPick,
            WorkingTreeOperation::Revert,
        ] {
            let (temp, repo) = init_test_repo("in_place_abort");
            configure_test_signature(&repo);
            write_file(&temp.path, "notes", "old");
            commit_all(&repo, "base notes");
            write_file(&temp.path, "tracked.txt", "changed");
            let target = commit_all(&repo, "target");
            write_file(&temp.path, "tracked.txt", "later");
            let before = commit_all(&repo, "later");
            let mut service = GitService::open(temp.path_str()).unwrap();
            write_file(&temp.path, "notes", "staged draft");
            service.stage_file("notes").unwrap();
            write_file(&temp.path, "notes", "unstaged draft");
            if operation == WorkingTreeOperation::CherryPick {
                service
                    .cherry_pick_commit(&target.to_string(), false)
                    .unwrap();
            } else {
                service.revert_commit(&target.to_string(), false).unwrap();
            }
            drop(service);
            let mut service = GitService::open(temp.path_str()).unwrap();
            let dirty = service.load_dirty_snapshot().unwrap();
            assert_eq!(dirty.operation, operation);
            assert_eq!(dirty.conflicted_files.len(), 1);
            service
                .resume_sequencer(operation, super::super::SequencerAction::Abort)
                .unwrap();
            assert_eq!(repo.head().unwrap().target(), Some(before));
            let dirty = service.load_dirty_snapshot().unwrap();
            assert_eq!(dirty.operation, WorkingTreeOperation::None);
            assert!(dirty.conflicted_files.is_empty());
            assert_eq!(dirty.staged_files.len(), 1);
            assert_eq!(dirty.unstaged_files.len(), 1);
            assert_eq!(
                fs::read(temp.path.join("notes")).unwrap(),
                b"unstaged draft"
            );
            let mut index = repo.index().unwrap();
            index.read(true).unwrap();
            let entry = index.get_path(std::path::Path::new("notes"), 0).unwrap();
            assert_eq!(repo.find_blob(entry.id).unwrap().content(), b"staged draft");
            assert_eq!(fs::read(temp.path.join("tracked.txt")).unwrap(), b"later");
        }
    }
}
