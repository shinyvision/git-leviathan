use git2::Oid;

use super::checkout::workdir_has_changes;
use super::helpers::{command_dir, index_has_conflicts, process_output_detail};
use super::process::spawn_git_command;
use super::{stashes, GitService};
use crate::services::git_error::GitError;

pub(super) fn maybe_stash_workdir(
    service: &mut GitService,
    context: &str,
) -> Result<Option<Oid>, GitError> {
    if !workdir_has_changes(service)? {
        return Ok(None);
    }

    // A linked worktree may push another stash before we can read refs/stash.
    // Identify this push by its unique message as Git applies checkout filters.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let message = format!(
        "Git Leviathan auto-stash {context} [{}.{}.{id}]",
        std::process::id(),
        epoch
    );
    let output = stash_command(
        service,
        &["stash", "push", "--include-untracked", "-m", &message],
    )?;
    if !output.status.success() {
        return Err(GitError::StashFailed(process_output_detail(&output)));
    }
    let log = service
        .repo
        .reflog("refs/stash")
        .map_err(|e| GitError::StashFailed(e.to_string()))?;
    Ok(log
        .iter()
        .find(|e| e.message().is_some_and(|s| s.ends_with(&message)))
        .map(|entry| entry.id_new()))
}

pub(super) fn stash_command(
    service: &GitService,
    command: &[&str],
) -> Result<std::process::Output, GitError> {
    let mut args = Vec::new();
    if service.repo.signature().is_err() {
        args.extend([
            "-c",
            "user.name=Git Leviathan",
            "-c",
            "user.email=git-leviathan@example.invalid",
        ]);
    }
    args.extend_from_slice(command);
    run_stash_command(service, &args, command.starts_with(&["stash", "push"]))
}

pub(super) fn run_stash_command(
    service: &GitService,
    args: &[&str],
    push: bool,
) -> Result<std::process::Output, GitError> {
    let dir = command_dir(&service.repo)?;
    let mut args = args.to_owned();
    if push {
        super::working_tree::protect_checkout_obstructions(service)?;
        let flags = spawn_git_command(
            &dir,
            &["ls-files", "--cached", "-v", "-z"],
            "inspect hidden index entries",
        )?;
        if !flags.status.success() {
            return Err(GitError::Other(process_output_detail(&flags)));
        }
        if flags
            .stdout
            .split(|b| *b == 0)
            .any(|entry| entry.first().is_some_and(u8::is_ascii_lowercase))
        {
            // A whole-tree stash runs reset --hard after storing the visible
            // changes. The path-limited form leaves assume-unchanged drafts in place.
            args.extend(["--", "."]);
        }
    }
    spawn_git_command(&dir, &args, "save local changes")
}

fn wait_for_clean_workdir(service: &GitService) -> bool {
    const POLL_INTERVAL_MS: u64 = 500;
    const MAX_POLLS: u32 = 10;

    for attempt in 0..MAX_POLLS {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS));
        }
        if let Ok(false) = workdir_has_changes(service) {
            return true;
        }
    }
    false
}

/// Restore this operation's worktree and index even if a linked worktree
/// has pushed another stash in the meantime.
pub(super) fn apply_autostash(
    service: &GitService,
    repo_dir: &str,
    stash: Oid,
) -> Result<stashes::StashApplyStatus, GitError> {
    let hash = stash.to_string();
    let output = spawn_git_command(
        repo_dir,
        &["stash", "apply", "--index", &hash],
        "restore auto-stash",
    )?;
    if !output.status.success() {
        if index_has_conflicts(&service.repo) {
            return Ok(stashes::StashApplyStatus::Conflicted);
        }
        return Err(GitError::StashFailed(process_output_detail(&output)));
    }
    // A cleanup failure leaves a recoverable copy. The restoration has
    // already succeeded, and its staged changes must be kept.
    if let Err(error) = stashes::drop_stash(service, &hash) {
        eprintln!(
            "git_leviathan: restored auto-stash {hash}, but could not drop its entry: {error}"
        );
    }
    Ok(stashes::StashApplyStatus::Applied)
}

pub(super) fn restore_stash(service: &GitService, stash: Option<Oid>, context: &str) {
    let Some(stash) = stash else { return };
    let restore = || -> Result<(), GitError> {
        if !wait_for_clean_workdir(service) {
            return Err(GitError::Other("the working tree has changes".into()));
        }
        let repo_dir = command_dir(&service.repo)?;
        match apply_autostash(service, &repo_dir, stash)? {
            stashes::StashApplyStatus::Applied => Ok(()),
            stashes::StashApplyStatus::Conflicted => {
                super::working_tree::discard_tracked_changes(service)?;
                Err(GitError::Other(
                    "the local changes conflicted with the checked-out files".into(),
                ))
            }
        }
    };
    if let Err(error) = restore() {
        let message = format!("Could not restore local changes after {context}: {error}. Your changes are saved in auto-stash {stash}.");
        super::notice::GitNotice::StashRetained(message).publish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::{init_test_repo, write_file};

    #[test]
    fn stashing_and_cleaning_up_a_conflict_preserve_assume_unchanged_files() {
        use crate::services::test_support::{commit_all, configure_test_signature};
        let (temp, repo) = init_test_repo("assume_unchanged_conflict");
        configure_test_signature(&repo);
        write_file(&temp.path, "settings", "base");
        commit_all(&repo, "settings");
        let mut service = GitService::open(temp.path_str()).unwrap();
        let flag = spawn_git_command(
            temp.path_str(),
            &["update-index", "--assume-unchanged", "settings"],
            "set flag",
        )
        .unwrap();
        assert!(flag.status.success());
        write_file(&temp.path, "settings", "private draft");
        write_file(&temp.path, "tracked.txt", "my edit");
        let stash = maybe_stash_workdir(&mut service, "before change")
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read(temp.path.join("settings")).unwrap(),
            b"private draft"
        );
        write_file(&temp.path, "tracked.txt", "different edit");
        let added = spawn_git_command(
            temp.path_str(),
            &["add", "--", "tracked.txt"],
            "stage selected file",
        )
        .unwrap();
        assert!(added.status.success());
        let committed = spawn_git_command(
            temp.path_str(),
            &["commit", "-m", "different edit"],
            "commit fixture",
        )
        .unwrap();
        assert!(committed.status.success());
        restore_stash(&service, Some(stash), "test");
        assert_eq!(
            std::fs::read(temp.path.join("settings")).unwrap(),
            b"private draft"
        );
        assert_eq!(
            std::fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"different edit"
        );
        assert_eq!(repo.refname_to_id("refs/stash").unwrap(), stash);
    }

    #[test]
    fn restoring_an_autostash_preserves_the_index_and_a_newer_stash() {
        let (temp, _repo) = init_test_repo("restore_autostash");
        let mut service = GitService::open(temp.path_str()).unwrap();
        write_file(&temp.path, "tracked.txt", "staged text");
        service.stage_file("tracked.txt").unwrap();
        write_file(&temp.path, "tracked.txt", "unstaged text");
        let ours = maybe_stash_workdir(&mut service, "before checkout").unwrap();
        write_file(&temp.path, "another", "independent stash");
        service.create_stash(Some("newer stash")).unwrap();
        let newer = stashes::load_stashes(&service)[0].hash.clone();
        restore_stash(&service, ours, "test");
        let dirty = service.load_dirty_snapshot().unwrap();
        assert_eq!(dirty.staged_files[0].path, "tracked.txt");
        assert_eq!(dirty.unstaged_files[0].path, "tracked.txt");
        assert_eq!(
            std::fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"unstaged text"
        );
        let mut index = service.repo.index().unwrap();
        index.read(true).unwrap();
        let entry = index
            .get_path(std::path::Path::new("tracked.txt"), 0)
            .unwrap();
        assert_eq!(
            service.repo.find_blob(entry.id).unwrap().content(),
            b"staged text"
        );
        let remaining = stashes::load_stashes(&service);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].hash, newer);
        assert!(!temp.path.join("another").exists());
    }
}
