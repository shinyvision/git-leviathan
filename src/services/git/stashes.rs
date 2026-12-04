use crate::services::{git_error::GitError, StashSnapshot};

use super::helpers::{command_dir, index_has_conflicts, process_output_detail, wrap_git2_error};
use super::process::spawn_git_command;
use super::GitService;

pub(super) fn load_stashes(service: &GitService) -> Vec<StashSnapshot> {
    let Ok(reflog) = service.repo.reflog("refs/stash") else {
        return Vec::new();
    };

    let mut stashes = Vec::with_capacity(reflog.len());
    for (idx, entry) in reflog.iter().enumerate() {
        let oid = entry.id_new();
        if oid.is_zero() {
            continue;
        }
        let Ok(commit) = service.repo.find_commit(oid) else {
            continue;
        };
        let parent_hash = commit
            .parent_id(0)
            .map(|id| id.to_string())
            .unwrap_or_default();
        let index_hash = commit.parent_id(1).ok().map(|id| id.to_string());
        let author = commit.author();
        let message = entry
            .message()
            .map(|s| s.to_string())
            .or_else(|| commit.summary().map(|s| s.to_string()))
            .unwrap_or_default();

        stashes.push(StashSnapshot {
            stash_index: idx,
            hash: oid.to_string(),
            parent_hash,
            index_hash,
            message,
            author_name: author.name().unwrap_or("Unknown").to_string(),
            authored_at: author.when().seconds(),
            authored_offset_minutes: author.when().offset_minutes(),
        });
    }

    stashes
}

#[derive(Debug, Clone, Copy)]
pub(super) enum StashApplyStatus {
    Applied,
    Conflicted,
}

const STASH_REF: &str = "refs/stash";

fn stash_index(reflog: &git2::Reflog, hash: &str) -> Result<usize, GitError> {
    reflog
        .iter()
        .position(|entry| entry.id_new().to_string() == hash)
        .ok_or_else(|| GitError::StashFailed(format!("stash {hash} no longer exists")))
}

pub(super) fn create_stash(service: &GitService, message: Option<&str>) -> Result<(), GitError> {
    super::working_tree::protect_checkout_obstructions(service)?;
    let repo_dir = command_dir(&service.repo)?;
    let mut args: Vec<&str> = vec!["stash", "push", "--include-untracked"];
    if let Some(message) = message.map(str::trim).filter(|m| !m.is_empty()) {
        args.push("-m");
        args.push(message);
    }
    let output = spawn_git_command(&repo_dir, &args, "stash push")
        .map_err(|e| GitError::StashFailed(e.to_string()))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(GitError::StashFailed(if stderr.is_empty() {
            "git stash push failed".to_string()
        } else {
            stderr
        }))
    }
}

pub(super) fn apply_stash(service: &GitService, hash: &str) -> Result<StashApplyStatus, GitError> {
    let reflog = service
        .repo
        .reflog(STASH_REF)
        .map_err(|e| wrap_git2_error("read stash list", e))?;
    stash_index(&reflog, hash)?;
    let dir = command_dir(&service.repo)?;
    let output = spawn_git_command(&dir, &["stash", "apply", hash], "stash apply")?;
    if output.status.success() {
        Ok(StashApplyStatus::Applied)
    } else if index_has_conflicts(&service.repo) {
        Ok(StashApplyStatus::Conflicted)
    } else {
        Err(GitError::StashFailed(process_output_detail(&output)))
    }
}

pub(super) fn pop_stash(service: &GitService, hash: &str) -> Result<StashApplyStatus, GitError> {
    let outcome = apply_stash(service, hash)?;
    if matches!(outcome, StashApplyStatus::Applied) {
        drop_stash(service, hash).map_err(|e| {
            GitError::StashFailed(format!(
                "changes from {hash} were applied, but removing the stash entry failed: {e}"
            ))
        })?;
    }
    Ok(outcome)
}

pub(super) fn drop_stash(service: &GitService, hash: &str) -> Result<(), GitError> {
    // All worktrees share the stash stack. Resolve its index while holding
    // the same ref lock that Git needs to push or remove another entry.
    let mut tx = service
        .repo
        .transaction()
        .map_err(|e| wrap_git2_error("start stash update", e))?;
    tx.lock_ref(STASH_REF)
        .map_err(|e| wrap_git2_error("lock stash list", e))?;
    let mut log = service
        .repo
        .reflog(STASH_REF)
        .map_err(|e| wrap_git2_error("read stash list", e))?;
    let index = stash_index(&log, hash)?;
    log.remove(index, true)
        .map_err(|e| wrap_git2_error("remove stash entry", e))?;
    let tip = log.get(0).map(|entry| entry.id_new());
    tx.set_reflog(STASH_REF, log)
        .map_err(|e| wrap_git2_error("update stash log", e))?;
    if index == 0 {
        match tip {
            Some(oid) => tx.set_target(STASH_REF, oid, None, "drop stash"),
            None => tx.remove(STASH_REF),
        }
        .map_err(|e| wrap_git2_error("update stash tip", e))?;
    }
    tx.commit()
        .map_err(|e| wrap_git2_error("save stash list", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::{commit_all, init_test_repo, write_file};

    /// Dropping by the stash's stable commit hash must remove that exact stash
    /// even after later stashes shift the reflog indices. Regression: the old
    /// index-based path would drop whatever now sat at the captured index.
    #[test]
    fn drop_stash_by_hash_targets_the_right_entry_after_indices_shift() {
        let (temp, repo) = init_test_repo("stash_hash_drop");
        // Ensure there is a committed file to modify for each stash.
        write_file(&temp.path, "tracked.txt", "base\n");
        commit_all(&repo, "base for stash test");

        let service = GitService::open(temp.path_str()).expect("open service");

        // Stash A (will end up at a higher index as more are pushed).
        write_file(&temp.path, "tracked.txt", "change A\n");
        create_stash(&service, Some("stash A")).expect("stash A");
        let stash_a_hash = load_stashes(&service)
            .into_iter()
            .find(|s| s.message.contains("stash A"))
            .expect("stash A present")
            .hash;

        // Push two more stashes so A's index shifts (0 -> 2).
        write_file(&temp.path, "tracked.txt", "change B\n");
        create_stash(&service, Some("stash B")).expect("stash B");
        write_file(&temp.path, "tracked.txt", "change C\n");
        create_stash(&service, Some("stash C")).expect("stash C");

        // A is no longer at index 0; confirm the shift really happened.
        let before = load_stashes(&service);
        assert_eq!(before.len(), 3);
        let a_index = before
            .iter()
            .find(|s| s.hash == stash_a_hash)
            .expect("A still present")
            .stash_index;
        assert_ne!(a_index, 0, "A should have shifted off index 0");

        // Drop by A's stable hash.
        drop_stash(&service, &stash_a_hash).expect("drop A by hash");

        let after = load_stashes(&service);
        assert_eq!(after.len(), 2, "exactly one stash dropped");
        assert!(
            after.iter().all(|s| s.hash != stash_a_hash),
            "stash A must be the one dropped"
        );
        assert!(
            after.iter().any(|s| s.message.contains("stash B")),
            "stash B must survive"
        );
        assert!(
            after.iter().any(|s| s.message.contains("stash C")),
            "stash C must survive"
        );
    }

    #[test]
    fn concurrent_stash_writer_preserves_the_stack_then_pop_removes_only_the_selection() {
        let (temp, repo) = init_test_repo("stash_concurrency");
        write_file(&temp.path, "tracked.txt", "base");
        commit_all(&repo, "base");
        let service = GitService::open(temp.path_str()).unwrap();
        write_file(&temp.path, "tracked.txt", "first");
        create_stash(&service, Some("first")).unwrap();
        write_file(&temp.path, "tracked.txt", "second");
        create_stash(&service, Some("second")).unwrap();
        let before = load_stashes(&service);
        let selected = &before[0].hash;
        let older = &before[1].hash;
        let mut writer = repo.transaction().unwrap();
        writer.lock_ref(STASH_REF).unwrap();
        assert!(drop_stash(&service, selected).is_err());
        assert_eq!(
            repo.refname_to_id(STASH_REF).unwrap().to_string(),
            *selected
        );
        assert_eq!(load_stashes(&service).len(), 2);
        drop(writer);
        assert!(matches!(
            pop_stash(&service, selected).unwrap(),
            StashApplyStatus::Applied
        ));
        assert_eq!(
            std::fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"second"
        );
        assert_eq!(repo.refname_to_id(STASH_REF).unwrap().to_string(), *older);
        let remaining = load_stashes(&service);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].hash, *older);
        drop_stash(&service, older).unwrap();
        assert_eq!(
            repo.refname_to_id(STASH_REF).unwrap_err().code(),
            git2::ErrorCode::NotFound
        );
        assert!(load_stashes(&service).is_empty());
    }

    #[test]
    fn drop_stash_by_missing_hash_errors_instead_of_dropping_wrong_entry() {
        let (temp, repo) = init_test_repo("stash_hash_missing");
        write_file(&temp.path, "tracked.txt", "base\n");
        commit_all(&repo, "base");
        let service = GitService::open(temp.path_str()).expect("open service");
        write_file(&temp.path, "tracked.txt", "change\n");
        create_stash(&service, Some("only stash")).expect("stash");

        let result = drop_stash(&service, "0000000000000000000000000000000000000000");
        assert!(result.is_err(), "dropping a non-existent hash must error");
        assert_eq!(load_stashes(&service).len(), 1, "the real stash survives");
    }
}
