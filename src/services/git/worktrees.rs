use std::path::{Path, PathBuf};

use crate::core::WorktreeInfo;
use crate::services::git::helpers::{command_dir, process_output_detail, wrap_git2_error};
use crate::services::{
    git_detect::{open_repository, primary_repository_path},
    git_error::GitError,
};

use super::hooks::{self, PostHook};
use super::GitService;

pub(super) fn list_worktrees(service: &GitService) -> Result<Vec<WorktreeInfo>, GitError> {
    Ok(registered_worktrees(service)?
        .into_iter()
        .map(|(worktree, _)| worktree)
        .collect())
}

pub(super) fn ensure_branch_available(
    service: &GitService,
    name: &str,
    allow_current: bool,
) -> Result<(), GitError> {
    let current = service
        .repo
        .path()
        .canonicalize()
        .map_err(|e| GitError::Other(e.to_string()))?;
    let reference = format!("refs/heads/{name}");
    for (worktree, admin) in registered_worktrees(service)? {
        let pending = match std::fs::read(admin.join("rebase-merge/update-refs")) {
            Ok(bytes) => bytes
                .split(|&c| c == b'\n')
                .any(|line| line == reference.as_bytes()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                return Err(GitError::Other(format!(
                    "read queued rebase references: {e}"
                )))
            }
        };
        let active = allow_current
            && admin == current
            && service.current_branch_name().as_deref() == Some(name);
        if pending || (worktree.branch_name == name && !active) {
            return Err(GitError::CheckoutFailed {
                branch: name.into(),
                reason: format!(
                    "already checked out or reserved at '{}'",
                    worktree.path.display()
                ),
            });
        }
    }
    Ok(())
}

fn registered_worktrees(service: &GitService) -> Result<Vec<(WorktreeInfo, PathBuf)>, GitError> {
    let mut results = Vec::new();

    let primary_path = primary_repository_path(&service.repo)?;
    let primary = open_repository(&primary_path)
        .map_err(|e| wrap_git2_error("open primary repository", e))?;
    let (primary_head, primary_branch) = primary_head_info(&primary);
    results.push((
        WorktreeInfo {
            path: primary_path,
            branch_name: primary_branch,
            head_hash: primary_head,
            is_primary: true,
            is_locked: false,
            is_prunable: false,
        },
        primary.path().to_owned(),
    ));

    let names = service
        .repo
        .worktrees()
        .map_err(|e| wrap_git2_error("enumerate worktrees", e))?;
    for name in names.iter_bytes() {
        let admin = primary
            .path()
            .join("worktrees")
            .join(super::paths::native_bytes(name));
        let path = registered_path(&admin)?;
        let is_locked = admin
            .join("locked")
            .try_exists()
            .map_err(|e| GitError::Other(e.to_string()))?;
        let is_prunable = !is_locked
            && !path
                .try_exists()
                .map_err(|e| GitError::Other(e.to_string()))?;
        // Administrative HEAD remains authoritative even if this path is offline or reused.
        let head = std::fs::read_to_string(admin.join("HEAD")).map_err(|e| {
            GitError::Other(format!("read HEAD for worktree '{}': {e}", path.display()))
        })?;
        let (head_hash, branch_name) =
            if let Some(reference) = head.trim_end_matches(['\r', '\n']).strip_prefix("ref: ") {
                let hash = primary
                    .refname_to_id(reference)
                    .map(|id| id.to_string())
                    .unwrap_or_default();
                (
                    hash,
                    reference
                        .strip_prefix("refs/heads/")
                        .unwrap_or(reference)
                        .to_owned(),
                )
            } else {
                (
                    head.trim_end_matches(['\r', '\n']).to_owned(),
                    reserved_branch(&admin).unwrap_or_else(|| "HEAD".into()),
                )
            };
        results.push((
            WorktreeInfo {
                path,
                branch_name,
                head_hash,
                is_primary: false,
                is_locked,
                is_prunable,
            },
            admin,
        ));
    }

    Ok(results)
}

fn registered_path(admin: &Path) -> Result<PathBuf, GitError> {
    let bytes = std::fs::read(admin.join("gitdir"))
        .map_err(|e| GitError::Other(format!("read registered worktree link: {e}")))?;
    let link = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let link = super::paths::native_bytes(link.strip_suffix(b"\r").unwrap_or(link));
    let parent = link
        .parent()
        .ok_or_else(|| GitError::Other("empty registered worktree link".into()))?;
    if parent.is_absolute() {
        return Ok(parent.to_owned());
    }
    // Resolve Git's relative link lexically. Resolving symlinks here could
    // conflate two registrations when a formerly offline path is reused.
    let mut path = admin.to_owned();
    for component in parent.components() {
        match component {
            std::path::Component::ParentDir => {
                path.pop();
            }
            std::path::Component::CurDir => {}
            _ => path.push(component.as_os_str()),
        }
    }
    Ok(path)
}

fn primary_head_info(repo: &git2::Repository) -> (String, String) {
    if repo.is_bare()
        && repo
            .config()
            .and_then(|c| c.get_bool("core.bare"))
            .unwrap_or(true)
    {
        return (String::new(), String::new());
    }
    let head = repo.head().ok();
    let head_hash = head
        .as_ref()
        .and_then(|h| h.target())
        .map(|oid| oid.to_string())
        .unwrap_or_default();
    let branch_name = if super::rebase::in_progress(repo.state())
        || repo.state() == git2::RepositoryState::Bisect
    {
        reserved_branch(repo.path())
    } else {
        None
    };
    let branch_name = branch_name
        .or_else(|| {
            repo.find_reference("HEAD").ok().and_then(|head| {
                head.symbolic_target()?
                    .strip_prefix("refs/heads/")
                    .map(str::to_owned)
            })
        })
        .or_else(|| head.as_ref().and_then(|h| h.shorthand().map(str::to_owned)))
        .unwrap_or_default();
    (head_hash, branch_name)
}

fn reserved_branch(admin: &Path) -> Option<String> {
    ["rebase-merge/head-name", "rebase-apply/head-name"]
        .into_iter()
        .find_map(|name| std::fs::read_to_string(admin.join(name)).ok())
        .and_then(|name| {
            name.trim_end_matches(['\r', '\n'])
                .strip_prefix("refs/heads/")
                .map(str::to_owned)
        })
        .or_else(|| {
            std::fs::read_to_string(admin.join("BISECT_START"))
                .ok()
                .map(|name| name.trim_end_matches(['\r', '\n']).to_owned())
                .filter(|name| {
                    git2::Branch::name_is_valid(name).unwrap_or(false)
                        && git2::Oid::from_str(name).is_err()
                })
        })
}

/// Create a new worktree at `path`.
///
/// - `new_branch_name: Some(name)` — if a local branch with `name` already
///   exists, check it out into the worktree; otherwise create a new local
///   branch at `ref_to_checkout`'s commit. If `ref_to_checkout` is a
///   remote-tracking ref (e.g. `origin/foo`), the new branch's upstream is
///   set accordingly.
/// - `new_branch_name: None` — `ref_to_checkout` MUST be the short name of
///   an existing local branch (e.g. `"main"`); the worktree checks out that
///   branch directly. Passing a tag, remote ref, or SHA in this arm returns
///   a `GitError::Other("find ref for …")`.
pub(super) fn add_worktree(
    service: &GitService,
    path: &Path,
    new_branch_name: Option<&str>,
    ref_to_checkout: &str,
) -> Result<(), GitError> {
    let explicit = ref_to_checkout.starts_with("refs/");
    let resolve = |prefix: &str| {
        service
            .repo
            .find_reference(&format!("{prefix}/{ref_to_checkout}"))
            .ok()
    };
    // Short branch inputs remain supported by existing callers. The picker
    // supplies fully qualified refs so a tag or a second branch cannot win.
    let reference = if explicit {
        service.repo.find_reference(ref_to_checkout).ok()
    } else {
        resolve("refs/heads").or_else(|| resolve("refs/remotes"))
    };
    let object = match &reference {
        Some(reference) => reference.peel(git2::ObjectType::Commit),
        None => service.repo.revparse_single(ref_to_checkout),
    }
    .map_err(|e| wrap_git2_error(&format!("resolve ref '{ref_to_checkout}'"), e))?;
    let commit = object
        .peel_to_commit()
        .map_err(|e| wrap_git2_error(&format!("peel '{ref_to_checkout}' to commit"), e))?;

    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| GitError::Other(format!("invalid worktree path '{}'", path.display())))?;

    let branch = new_branch_name.unwrap_or_else(|| {
        ref_to_checkout
            .strip_prefix("refs/heads/")
            .unwrap_or(ref_to_checkout)
    });
    // An offline worktree still owns its administrative files. Reclaim
    // stale entries only for this path, respecting Git's worktree lock.
    if let Ok(existing) = service.repo.find_worktree(name) {
        if existing.path() == path && existing.is_prunable(None).unwrap_or(false) {
            existing
                .prune(None)
                .map_err(|e| wrap_git2_error("prune stale worktree metadata", e))?;
        } else {
            return Err(GitError::Other(format!(
                "worktree name '{name}' is already in use at '{}'",
                existing.path().display(),
            )));
        }
    }
    let primary = open_repository(&primary_repository_path(&service.repo)?)
        .map_err(|e| wrap_git2_error("open primary repository", e))?;
    let admin = primary.path().join("worktrees").join(name);
    if admin.exists() {
        std::fs::remove_dir(&admin).map_err(|e| {
            GitError::Other(format!(
                "cannot reuse worktree metadata '{}': {e}",
                admin.display()
            ))
        })?;
    }

    ensure_branch_available(service, branch, false)?;
    let create = match service.repo.find_branch(branch, git2::BranchType::Local) {
        Ok(_) => false,
        Err(e) if e.code() == git2::ErrorCode::NotFound && new_branch_name.is_some() => true,
        Err(e) => return Err(wrap_git2_error(&format!("find ref for '{branch}'"), e)),
    };
    if create && !git2::Branch::name_is_valid(branch).unwrap_or(false) {
        return Err(GitError::InvalidBranchName(branch.into()));
    }
    let upstream = reference
        .as_ref()
        .and_then(|r| r.name())
        .and_then(|name| name.strip_prefix("refs/remotes/"))
        .filter(|_| create);
    // Run post-checkout once, after the new branch and tracking settings are ready.
    let mut hooks_config = std::ffi::OsString::from("core.hooksPath=");
    hooks_config.push(primary.path().join("HEAD"));
    let mut command = std::process::Command::new("git");
    command
        .current_dir(command_dir(&service.repo)?)
        .arg("-c")
        .arg(hooks_config)
        .args(["worktree", "add"]);
    if create {
        command
            .args(["--detach", "--"])
            .arg(path)
            .arg(commit.id().to_string());
    } else {
        command.arg("--").arg(path).arg(branch);
    }
    let output = super::process::spawn_program(command, &[], "add worktree")?;
    if !output.status.success() {
        return Err(GitError::Other(process_output_detail(&output)));
    }

    if create {
        // Git's worktree add -b creates the ref even if the directory cannot
        // be populated. Attach it only after the detached checkout succeeds.
        let attach = || {
            let added = GitService::open(
                path.to_str()
                    .ok_or_else(|| GitError::Other("invalid worktree path".into()))?,
            )
            .map_err(|e| wrap_git2_error("open new worktree", e))?;
            // Native Git can upgrade the repo format during worktree add.
            // Copy its current config after that upgrade, before attaching the new ref.
            let config = upstream
                .map(|remote| super::checkout::prepare_tracking_config(service, branch, remote))
                .transpose()?;
            super::checkout::checkout_tip(&added, branch, None, commit.id(), "create worktree")?;
            if let Some(config) = config {
                config.publish()?;
            }
            Ok(())
        };
        if let Err(failure) = attach() {
            if let Err(cleanup) = remove_worktree(service, path) {
                return Err(GitError::Other(format!(
                    "{failure}. Could not remove new detached worktree: {cleanup}"
                )));
            }
            return Err(failure);
        }
    }

    // `git worktree add` runs post-checkout in the new worktree, coming from
    // the null commit.
    if let Ok(added) = git2::Repository::open(path) {
        let current = hooks::head_commit(&added);
        hooks::run(
            &added,
            PostHook::Checkout {
                previous: git2::Oid::zero(),
                current,
                branch_checkout: true,
            },
        );
    }

    Ok(())
}

/// Keep the registered spelling until the administrative identity is known.
fn registered_target(
    service: &GitService,
    path: &Path,
) -> Result<(WorktreeInfo, PathBuf), GitError> {
    let absolute = std::path::absolute(path).map_err(|e| GitError::Other(e.to_string()))?;
    let mut registrations = registered_worktrees(service)?;
    // Match the exact registered name before considering an alternate spelling.
    let index = registrations
        .iter()
        .position(|(wt, _)| wt.path == absolute)
        .or_else(|| {
            let canonical = path.canonicalize().ok()?;
            registrations
                .iter()
                .position(|(wt, _)| wt.path == canonical)
        })
        .ok_or_else(|| {
            GitError::Other(format!("no worktree registered at '{}'", path.display()))
        })?;
    Ok(registrations.swap_remove(index))
}

fn verify_directory(path: &Path, admin: &Path) -> Result<(), GitError> {
    let expected = admin.canonicalize().map_err(|e| {
        GitError::Other(format!("locate registration for '{}': {e}", path.display()))
    })?;
    let actual = open_repository(path)
        .ok()
        .and_then(|repo| repo.path().canonicalize().ok());
    if actual.as_deref() != Some(&expected) {
        return Err(GitError::Other(format!(
            "'{}' no longer contains its registered worktree",
            path.display()
        )));
    }
    Ok(())
}

pub(super) fn validate_worktree(service: &GitService, path: &Path) -> Result<(), GitError> {
    let (wt, admin) = registered_target(service, path)?;
    verify_directory(&wt.path, &admin)
}

/// Remove a linked worktree by path.
///
/// - If `path` is the primary workdir, returns `Ok(())` without touching
///   anything — the primary worktree (and its branch) is not deletable
///   through this entry point.
/// - If the linked worktree is locked, it is automatically unlocked
///   before pruning. The branch reference the worktree pointed at is
///   left in place.
pub(super) fn remove_worktree(service: &GitService, path: &Path) -> Result<(), GitError> {
    let (wt, admin) = registered_target(service, path)?;
    if wt.is_primary {
        return Ok(());
    }
    match std::fs::symlink_metadata(&wt.path) {
        Ok(_) => verify_directory(&wt.path, &admin)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && wt.is_prunable => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(GitError::Other(format!(
                "worktree '{}' is unavailable and its registration is reserved",
                wt.path.display()
            )));
        }
        Err(e) => {
            return Err(GitError::Other(format!(
                "inspect '{}': {e}",
                wt.path.display()
            )))
        }
    }
    let mut command = std::process::Command::new("git");
    command
        .current_dir(command_dir(&service.repo)?)
        .args(["worktree", "remove", "--"])
        .arg(&wt.path);
    let lock = admin.join("locked");
    let saved_lock = if wt.is_locked {
        // Temporarily move the exact lock file. Git and libgit2 format lock
        // reasons differently, and the original bytes may not be UTF-8.
        let saved =
            tempfile::NamedTempFile::new_in(admin.parent().expect("linked worktree registration"))
                .map_err(|e| GitError::Other(format!("save worktree lock: {e}")))?
                .into_temp_path();
        std::fs::rename(&lock, &saved)
            .map_err(|e| GitError::Other(format!("unlock worktree: {e}")))?;
        Some(saved)
    } else {
        None
    };
    let result =
        super::process::capture_program(command, "remove worktree", None).and_then(|out| {
            if out.status.success() {
                Ok(())
            } else {
                Err(GitError::Other(process_output_detail(&out)))
            }
        });
    if let Err(failure) = result {
        if let Some(saved) = saved_lock {
            saved.persist_noclobber(&lock).map_err(|e| {
                GitError::Other(format!("{failure}; could not restore worktree lock: {e}"))
            })?;
        }
        return Err(failure);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::process::spawn_git_command;
    use super::*;
    use crate::services::git::GitService;
    use crate::services::test_support::init_test_repo;

    struct CleanupDir(std::path::PathBuf);
    impl Drop for CleanupDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn unique_wt_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "git_leviathan_wt_{tag}_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ))
    }

    #[test]
    fn list_worktrees_returns_primary_only_when_no_extras() {
        let (temp, _repo) = init_test_repo("worktrees_list_primary");
        let service = GitService::open(temp.path_str()).expect("open service");
        let worktrees = list_worktrees(&service).expect("list worktrees");
        assert_eq!(worktrees.len(), 1);
        let primary = &worktrees[0];
        assert!(primary.is_primary, "expected primary=true for sole entry");
        assert_eq!(
            primary.path,
            temp.path.canonicalize().expect("canonicalize primary"),
        );
    }

    #[test]
    fn list_worktrees_from_secondary_includes_primary() {
        let (temp, repo) = init_test_repo("worktrees_list_from_secondary");
        let default_branch = repo.head().unwrap().shorthand().unwrap().to_string();
        let primary_service = GitService::open(temp.path_str()).expect("open primary service");
        let wt_path = unique_wt_path("from_secondary");
        let _cleanup = CleanupDir(wt_path.clone());
        add_worktree(
            &primary_service,
            &wt_path,
            Some("feat-sec"),
            &default_branch,
        )
        .expect("add secondary");

        // Open service FROM the secondary worktree path.
        let secondary_service =
            GitService::open(wt_path.to_str().unwrap()).expect("open secondary service");
        let worktrees = list_worktrees(&secondary_service).expect("list from secondary");

        // Must include an entry flagged is_primary=true whose path is the
        // original repo root — otherwise the UI can't route checkout of the
        // primary's branch into a focus-swap.
        let primary_entry = worktrees
            .iter()
            .find(|w| w.is_primary)
            .expect("primary entry present when opened from secondary");
        assert_eq!(
            primary_entry.path,
            temp.path.canonicalize().expect("canon primary"),
        );
        assert_eq!(primary_entry.branch_name, default_branch);
    }

    #[test]
    fn local_branch_actions_preserve_a_branch_checked_out_in_another_worktree() {
        use crate::services::test_support::{commit_all, write_file};
        let (temp, repo) = init_test_repo("other_worktree_branch");
        let head = repo.head().unwrap().shorthand().unwrap().to_owned();
        let mut service = GitService::open(temp.path_str()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let linked = dir.path().join("linked");
        add_worktree(&service, &linked, Some("linked"), &head).unwrap();
        let original = repo.head().unwrap().target();
        write_file(&temp.path, "tracked.txt", "primary edit");
        commit_all(&repo, "advance primary");
        assert!(service.checkout_branch("linked").is_err());
        assert!(service
            .fast_forward_branch_to_branch("linked", &head)
            .is_err());
        assert!(service.rename_branch("linked", "other", false).is_err());
        assert!(service.delete_branch("linked", false, true).is_err());
        assert_eq!(
            git2::Repository::open(&linked)
                .unwrap()
                .head()
                .unwrap()
                .target(),
            original
        );
        assert_eq!(
            std::fs::read(linked.join("tracked.txt")).unwrap(),
            b"base\n"
        );
    }

    #[test]
    fn orphan_branch_stays_with_its_worktree_until_its_owner_checks_out_the_remote() {
        use crate::services::test_support::{
            create_branch, create_remote_tracking_branch, write_file,
        };
        let (temp, repo) = init_test_repo("unborn_worktree_owner");
        let primary = GitService::open(temp.path_str()).unwrap();
        let original = primary.current_branch_name().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let peer = dir.path().join("peer");
        add_worktree(&primary, &peer, Some("peer"), &original).unwrap();
        let mut other = GitService::open(peer.to_str().unwrap()).unwrap();
        repo.remote("origin", temp.path_str()).unwrap();
        create_remote_tracking_branch(&repo, "origin/unborn");
        create_branch(&repo, "for-rename");
        let oid = repo.head().unwrap().target().unwrap().to_string();
        let git = |args: &[&str]| {
            let out = spawn_git_command(temp.path_str(), args, "set up orphan branch").unwrap();
            assert!(out.status.success(), "{}", process_output_detail(&out));
            out.stdout
        };
        git(&["switch", "--orphan", "unborn"]);
        write_file(&temp.path, "draft", "first draft");
        git(&["add", "draft"]);
        let before = git(&["status", "--porcelain", "--branch"]);
        assert!(other.checkout_remote_branch("origin/unborn").is_err());
        assert!(other.create_branch_at_commit("unborn", &oid).is_err());
        assert!(other.rename_branch("for-rename", "unborn", false).is_err());
        assert!(
            add_worktree(&other, &dir.path().join("third"), Some("unborn"), &original).is_err()
        );
        assert_eq!(git(&["status", "--porcelain", "--branch"]), before);
        assert!(repo
            .config()
            .unwrap()
            .get_string("branch.unborn.remote")
            .is_err());
        let mut owner = primary;
        let lock = repo.path().join("config.lock");
        std::fs::write(&lock, "busy").unwrap();
        assert!(owner.checkout_remote_branch("origin/unborn").is_err());
        assert_eq!(git(&["status", "--porcelain", "--branch"]), before);
        assert_eq!(std::fs::read(&lock).unwrap(), b"busy");
        std::fs::remove_file(lock).unwrap();
        owner.checkout_remote_branch("origin/unborn").unwrap();
        assert_eq!(git(&["show", ":draft"]), b"first draft");
        assert_eq!(
            std::fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"base\n"
        );
        assert_eq!(git(&["diff", "--cached", "--name-only"]), b"draft\n");
    }

    #[test]
    fn fast_forward_respects_intermediate_branches_queued_in_another_rebase() {
        use crate::services::test_support::{commit_all, create_branch, write_file};
        let (temp, repo) = init_test_repo("queued_rebase_ownership");
        let mut primary = GitService::open(temp.path_str()).unwrap();
        let main = primary.current_branch_name().unwrap();
        let original = repo.head().unwrap().target().unwrap();
        create_branch(&repo, "intermediate");
        let dir = tempfile::tempdir().unwrap();
        let peer = dir.path().join("peer");
        add_worktree(&primary, &peer, Some("peer"), &main).unwrap();
        let peer_repo = git2::Repository::open(peer).unwrap();
        let state = peer_repo.path().join("rebase-merge");
        std::fs::create_dir(&state).unwrap();
        std::fs::write(
            state.join("update-refs"),
            format!(
                "refs/heads/intermediate\n{original}\n{}\n",
                git2::Oid::zero()
            ),
        )
        .unwrap();
        write_file(&temp.path, "tracked.txt", "next");
        commit_all(&repo, "advance main");
        assert!(primary
            .fast_forward_branch_to_branch("intermediate", &main)
            .is_err());
        assert_eq!(
            repo.refname_to_id("refs/heads/intermediate").unwrap(),
            original
        );
    }

    #[test]
    fn rebasing_in_a_linked_worktree_keeps_its_original_branch_reserved() {
        use crate::services::test_support::{commit_all, configure_test_signature, write_file};
        let (temp, repo) = init_test_repo("worktree_rebase");
        configure_test_signature(&repo);
        let main = repo.head().unwrap().shorthand().unwrap().to_owned();
        let mut primary = GitService::open(temp.path_str()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let linked = dir.path().join("linked");
        add_worktree(&primary, &linked, Some("linked"), &main).unwrap();
        let mut secondary = GitService::open(linked.to_str().unwrap()).unwrap();
        write_file(&linked, "tracked.txt", "linked");
        commit_all(&secondary.repo, "linked edits");
        write_file(&temp.path, "tracked.txt", "primary");
        commit_all(&repo, "primary edits");
        secondary.rebase_current_onto("linked", &main).unwrap();
        assert!(secondary.repo.head_detached().unwrap());
        assert!(primary.checkout_branch("linked").is_err());
        assert!(primary.delete_branch("linked", false, true).is_err());
        secondary
            .resume_sequencer(
                crate::core::WorkingTreeOperation::Rebase,
                crate::services::git::SequencerAction::Abort,
            )
            .unwrap();
        assert_eq!(secondary.current_branch_name().as_deref(), Some("linked"));
    }

    #[test]
    fn add_worktree_creates_new_branch_and_dir() {
        let (temp, repo) = init_test_repo("worktrees_add_new_branch");
        let default_branch = repo
            .head()
            .expect("repo should have head")
            .shorthand()
            .expect("head should be utf-8")
            .to_string();
        let service = GitService::open(temp.path_str()).expect("open service");
        let wt_path = unique_wt_path("new");
        let _cleanup = CleanupDir(wt_path.clone());

        add_worktree(&service, &wt_path, Some("feature-x"), &default_branch)
            .expect("add_worktree with new branch should succeed");

        assert!(wt_path.exists(), "worktree directory should exist");
        assert!(wt_path.join(".git").exists(), ".git pointer should exist");

        let worktrees = list_worktrees(&service).expect("list after add");
        assert_eq!(worktrees.len(), 2);
        let added = worktrees
            .iter()
            .find(|w| !w.is_primary)
            .expect("found secondary");
        assert_eq!(added.branch_name, "feature-x");

        let repo = git2::Repository::open(temp.path_str()).unwrap();
        assert!(repo
            .find_branch("feature-x", git2::BranchType::Local)
            .is_ok());
    }

    #[test]
    fn new_worktree_uses_the_selected_branch_when_a_tag_has_the_same_name() {
        let (temp, repo) = init_test_repo("branch_tag_worktree");
        let old = repo.head().unwrap().peel_to_commit().unwrap();
        repo.tag_lightweight("release", old.as_object(), false)
            .unwrap();
        crate::services::test_support::write_file(&temp.path, "tracked.txt", "new branch tip");
        let tip = crate::services::test_support::commit_all(&repo, "new tip");
        crate::services::test_support::create_branch(&repo, "release");
        let service = GitService::open(temp.path_str()).unwrap();
        let target = unique_wt_path("same_named_tag");
        let _cleanup = CleanupDir(target.clone());
        add_worktree(
            &service,
            &target,
            Some("from-release"),
            "refs/heads/release",
        )
        .unwrap();
        assert_eq!(
            git2::Repository::open(target)
                .unwrap()
                .head()
                .unwrap()
                .target(),
            Some(tip)
        );
    }

    #[test]
    fn add_worktree_with_existing_branch_checks_it_out() {
        use crate::services::test_support::create_branch;
        let (temp, repo) = init_test_repo("worktrees_add_existing");
        let default_branch = repo
            .head()
            .expect("repo should have head")
            .shorthand()
            .expect("head should be utf-8")
            .to_string();
        create_branch(&repo, "existing-branch");
        let service = GitService::open(temp.path_str()).expect("open service");
        let wt_path = unique_wt_path("existing");
        let _cleanup = CleanupDir(wt_path.clone());

        add_worktree(&service, &wt_path, Some("existing-branch"), &default_branch)
            .expect("add worktree re-using existing branch");

        let worktrees = list_worktrees(&service).expect("list after add");
        let added = worktrees
            .iter()
            .find(|w| !w.is_primary)
            .expect("secondary present");
        assert_eq!(added.branch_name, "existing-branch");

        let repo = git2::Repository::open(temp.path_str()).unwrap();
        let local_count = repo
            .branches(Some(git2::BranchType::Local))
            .unwrap()
            .count();
        assert_eq!(local_count, 2, "{default_branch} + existing-branch");
    }

    #[test]
    fn add_worktree_with_same_branch_and_ref_reuses_branch() {
        use crate::services::test_support::create_branch;
        let (temp, repo) = init_test_repo("worktrees_add_same_name");
        create_branch(&repo, "shared");
        let service = GitService::open(temp.path_str()).expect("open service");
        let wt_path = unique_wt_path("same_name");
        let _cleanup = CleanupDir(wt_path.clone());

        add_worktree(&service, &wt_path, Some("shared"), "shared")
            .expect("same branch_name and ref should reuse existing branch");

        let worktrees = list_worktrees(&service).expect("list after add");
        let added = worktrees.iter().find(|w| !w.is_primary).expect("secondary");
        assert_eq!(added.branch_name, "shared");

        let repo = git2::Repository::open(temp.path_str()).unwrap();
        let local_count = repo
            .branches(Some(git2::BranchType::Local))
            .unwrap()
            .count();
        assert_eq!(local_count, 2, "no duplicate branch should be created");
    }

    #[test]
    fn add_worktree_rejects_valid_name_collision_without_deleting_it() {
        use crate::services::test_support::create_branch;
        let (temp, repo) = init_test_repo("worktrees_name_collision");
        let default_branch = repo.head().unwrap().shorthand().unwrap().to_string();
        create_branch(&repo, "one");
        create_branch(&repo, "two");
        let service = GitService::open(temp.path_str()).expect("open service");

        // Two worktree dirs sharing the same basename `feature` under
        // different parents — the second add must not prune the first.
        let base_a = unique_wt_path("collide_a");
        let base_b = unique_wt_path("collide_b");
        let wt_a = base_a.join("feature");
        let wt_b = base_b.join("feature");
        let _cleanup_a = CleanupDir(base_a.clone());
        let _cleanup_b = CleanupDir(base_b.clone());

        add_worktree(&service, &wt_a, Some("one"), &default_branch)
            .expect("first worktree should add");
        let marker = wt_a.join("keep.txt");
        std::fs::write(&marker, b"precious").expect("write marker into first worktree");

        let result = add_worktree(&service, &wt_b, Some("two"), &default_branch);
        assert!(
            result.is_err(),
            "adding a worktree whose name collides with a valid one must error"
        );
        assert!(
            marker.exists(),
            "the existing valid worktree's files must be left intact"
        );
    }

    #[test]
    fn add_worktree_creates_missing_parent_dirs() {
        let (temp, repo) = init_test_repo("worktrees_add_missing_parent");
        let default_branch = repo.head().unwrap().shorthand().unwrap().to_string();
        let service = GitService::open(temp.path_str()).expect("open service");
        // Path whose parent (and grandparent) doesn't exist yet.
        let base = unique_wt_path("missing_parent");
        let wt_path = base.join("nested").join("child");
        let _cleanup = CleanupDir(base.clone());

        add_worktree(&service, &wt_path, Some("feat-missing"), &default_branch)
            .expect("add should create missing parent chain");

        assert!(wt_path.exists(), "worktree dir created");
    }

    #[test]
    fn tracking_worktree_creation_with_a_busy_config_can_retry_at_the_same_path() {
        let (temp, repo) = init_test_repo("retry_tracking_worktree");
        let service = GitService::open(temp.path_str()).unwrap();
        let worktrees = tempfile::tempdir().unwrap();
        let path = worktrees.path().join("linked");
        repo.remote("origin", temp.path_str()).unwrap();
        crate::services::test_support::create_remote_tracking_branch(&repo, "origin/topic");
        let add = || add_worktree(&service, &path, Some("review"), "refs/remotes/origin/topic");
        let lock = repo.path().join("config.lock");
        std::fs::write(&lock, "busy").unwrap();
        assert!(add().is_err());
        assert!(!path.exists());
        assert!(repo.find_reference("refs/heads/review").is_err());
        std::fs::remove_file(lock).unwrap();
        add().unwrap();
        let mut peer = GitService::open(path.to_str().unwrap()).unwrap();
        assert_eq!(peer.current_branch_name().as_deref(), Some("review"));
        crate::services::test_support::create_remote_tracking_branch(&repo, "origin/another");
        peer.checkout_remote_branch("origin/another").unwrap();
        assert_eq!(peer.current_branch_name().as_deref(), Some("another"));
    }

    #[test]
    fn add_worktree_succeeds_when_path_exists_but_empty() {
        let (temp, repo) = init_test_repo("worktrees_add_empty_existing");
        let default_branch = repo.head().unwrap().shorthand().unwrap().to_string();
        let service = GitService::open(temp.path_str()).expect("open service");
        let wt_path = unique_wt_path("empty_existing");
        let _cleanup = CleanupDir(wt_path.clone());
        std::fs::create_dir_all(&wt_path).expect("pre-create empty dir");

        add_worktree(&service, &wt_path, Some("feat-empty"), &default_branch)
            .expect("add should tolerate pre-existing empty dir");

        assert!(wt_path.exists(), "worktree dir should be populated");
    }

    #[test]
    fn add_worktree_clears_stale_metadata_and_retries() {
        let (temp, repo) = init_test_repo("worktrees_stale_meta");
        let default_branch = repo.head().unwrap().shorthand().unwrap().to_string();
        let service = GitService::open(temp.path_str()).expect("open service");
        let wt_path = unique_wt_path("stale_meta");
        let _cleanup = CleanupDir(wt_path.clone());
        // Simulate leftover metadata from an aborted earlier add.
        let name = wt_path.file_name().unwrap().to_str().unwrap();
        let meta = service.repo.path().join("worktrees").join(name);
        std::fs::create_dir_all(&meta).expect("seed stale meta");

        add_worktree(&service, &wt_path, Some("stale-recover"), &default_branch)
            .expect("add should recover from stale metadata");

        assert!(wt_path.exists(), "worktree dir created");
    }

    #[test]
    fn add_worktree_fails_when_path_not_empty() {
        let (temp, _repo) = init_test_repo("worktrees_add_conflict");
        let service = GitService::open(temp.path_str()).expect("open service");
        let wt_path = unique_wt_path("conflict");
        let _cleanup = CleanupDir(wt_path.clone());
        std::fs::create_dir_all(&wt_path).expect("create conflict dir");
        std::fs::write(wt_path.join("something"), "nope").unwrap();

        let result = add_worktree(&service, &wt_path, Some("feature-y"), "HEAD");
        assert!(result.is_err(), "add should reject non-empty target");
    }

    #[cfg(unix)]
    #[test]
    fn aliased_offline_and_non_utf8_worktrees_keep_their_own_registration() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        let (temp, repo) = init_test_repo("worktree_identities");
        let primary = repo.head().unwrap().shorthand().unwrap().to_owned();
        let mut service = GitService::open(temp.path_str()).unwrap();
        let root = tempfile::tempdir().unwrap();
        let offline = root.path().join("offline");
        let backup = root.path().join("disconnected");
        let live = root
            .path()
            .join(std::ffi::OsStr::from_bytes(b"legacy-\xe9"));
        add_worktree(&service, &offline, Some("offline"), &primary).unwrap();
        repo.find_worktree("offline")
            .unwrap()
            .lock(Some("offline drive"))
            .unwrap();
        std::fs::rename(&offline, &backup).unwrap();
        let add = std::process::Command::new("git")
            .current_dir(&temp.path)
            .args(["worktree", "add", "-b", "live", "--"])
            .arg(&live)
            .arg("HEAD")
            .output()
            .unwrap();
        assert!(add.status.success());
        symlink(&live, &offline).unwrap();
        let rows = list_worktrees(&service).unwrap();
        assert!(rows
            .iter()
            .any(|row| row.path == live && row.branch_name == "live"));
        assert!(rows
            .iter()
            .any(|row| row.path == offline && row.branch_name == "offline"));
        assert!(service.checkout_branch("live").is_err());
        assert_eq!(
            service.current_branch_name().as_deref(),
            Some(primary.as_str())
        );
        assert!(validate_worktree(&service, &offline).is_err());
        assert!(validate_worktree(&service, &live).is_ok());
        assert!(remove_worktree(&service, &offline).is_err());
        assert!(live.is_dir());
        assert!(repo.path().join("worktrees/offline/locked").is_file());
        std::fs::remove_file(&offline).unwrap();
        remove_worktree(&service, &live).unwrap();
        assert!(!live.exists());
        assert!(backup.is_dir());
    }

    #[test]
    fn remove_missing_worktree_prunes_only_the_selected_unlocked_registration() {
        let (temp, repo) = init_test_repo("prune_one_worktree");
        let primary = repo.head().unwrap().shorthand().unwrap().to_owned();
        let service = GitService::open(temp.path_str()).unwrap();
        let root = tempfile::tempdir().unwrap();
        for name in ["gone", "reserved"] {
            let path = root.path().join(name);
            add_worktree(&service, &path, Some(name), &primary).unwrap();
            if name == "reserved" {
                repo.find_worktree(name)
                    .unwrap()
                    .lock(Some("offline drive"))
                    .unwrap();
            }
            std::fs::remove_dir_all(path).unwrap();
        }
        remove_worktree(&service, &root.path().join("gone")).unwrap();
        assert!(remove_worktree(&service, &root.path().join("reserved")).is_err());
        assert!(repo.find_worktree("gone").is_err());
        assert!(repo.find_branch("gone", git2::BranchType::Local).is_ok());
        assert!(matches!(
            repo.find_worktree("reserved").unwrap().is_locked().unwrap(),
            git2::WorktreeLockStatus::Locked(_)
        ));
    }

    #[test]
    fn remove_worktree_deletes_dir_and_metadata() {
        let (temp, repo) = init_test_repo("worktrees_remove");
        let default_branch = repo
            .head()
            .expect("repo should have head")
            .shorthand()
            .expect("head should be utf-8")
            .to_string();
        let service = GitService::open(temp.path_str()).expect("open service");
        let wt_path = unique_wt_path("remove");
        let _cleanup = CleanupDir(wt_path.clone());

        add_worktree(&service, &wt_path, Some("tmp"), &default_branch).expect("add worktree");

        remove_worktree(&service, &wt_path).expect("remove worktree");

        assert!(!wt_path.exists(), "worktree dir should be gone");
        let worktrees = list_worktrees(&service).expect("list after remove");
        assert_eq!(worktrees.len(), 1, "only primary should remain");
    }

    #[test]
    fn add_worktree_with_none_branch_checks_out_existing_branch() {
        use crate::services::test_support::{checkout_branch_for_setup, create_branch};
        let (temp, repo) = init_test_repo("worktrees_add_none");
        let default_branch = repo
            .head()
            .ok()
            .and_then(|h| h.shorthand().map(|s| s.to_string()))
            .expect("head shorthand");

        // Move the primary off `default_branch` so the worktree can claim it.
        create_branch(&repo, "other");
        checkout_branch_for_setup(&repo, "other");

        let service = GitService::open(temp.path_str()).expect("open service");
        let wt_path = unique_wt_path("none");
        let _cleanup = CleanupDir(wt_path.clone());

        add_worktree(&service, &wt_path, None, &default_branch)
            .expect("add_worktree with None branch_name should succeed");

        let worktrees = list_worktrees(&service).expect("list after add");
        let secondary = worktrees.iter().find(|w| !w.is_primary).expect("secondary");
        assert_eq!(secondary.branch_name, default_branch);
    }

    #[test]
    fn remove_worktree_auto_unlocks_locked_worktree() {
        let (temp, repo) = init_test_repo("worktrees_remove_locked");
        let default_branch = repo
            .head()
            .expect("repo should have head")
            .shorthand()
            .expect("head should be utf-8")
            .to_string();
        let service = GitService::open(temp.path_str()).expect("open service");
        let wt_path = unique_wt_path("locked");
        let _cleanup = CleanupDir(wt_path.clone());

        add_worktree(&service, &wt_path, Some("tmp-lock"), &default_branch).expect("add");

        let names = service.repo.worktrees().expect("worktrees list");
        let mut locked_name: Option<String> = None;
        for i in 0..names.len() {
            let Some(name) = names.get(i) else {
                continue;
            };
            let wt = service.repo.find_worktree(name).expect("find");
            if wt.path().canonicalize().ok().as_deref() == wt_path.canonicalize().ok().as_deref() {
                wt.lock(Some("test lock")).expect("lock");
                locked_name = Some(name.to_string());
                break;
            }
        }
        locked_name.expect("locked a worktree for the test");

        remove_worktree(&service, &wt_path).expect("remove should auto-unlock a locked worktree");

        assert!(!wt_path.exists(), "worktree dir should be gone");
        let worktrees = list_worktrees(&service).expect("list after remove");
        assert_eq!(worktrees.len(), 1, "only primary should remain");

        let repo = git2::Repository::open(temp.path_str()).unwrap();
        assert!(
            repo.find_branch("tmp-lock", git2::BranchType::Local)
                .is_ok(),
            "branch ref should survive worktree removal",
        );
    }

    #[test]
    fn remove_worktree_is_noop_for_primary() {
        let (temp, _repo) = init_test_repo("worktrees_remove_primary_noop");
        let service = GitService::open(temp.path_str()).expect("open service");

        remove_worktree(&service, &temp.path).expect("removing primary should be a no-op");

        let worktrees = list_worktrees(&service).expect("list after no-op");
        assert_eq!(worktrees.len(), 1, "primary must still exist");
        assert!(worktrees[0].is_primary);
        assert!(temp.path.exists(), "primary workdir must still exist");
    }

    #[test]
    fn remove_worktree_is_noop_for_primary_when_called_from_secondary() {
        let (temp, repo) = init_test_repo("worktrees_remove_primary_noop_from_secondary");
        let default_branch = repo.head().unwrap().shorthand().unwrap().to_string();
        let primary_service = GitService::open(temp.path_str()).expect("open primary service");
        let wt_path = unique_wt_path("noop_from_secondary");
        let _cleanup = CleanupDir(wt_path.clone());
        add_worktree(
            &primary_service,
            &wt_path,
            Some("feat-noop"),
            &default_branch,
        )
        .expect("add secondary");

        let secondary_service =
            GitService::open(wt_path.to_str().unwrap()).expect("open secondary service");

        remove_worktree(&secondary_service, &temp.path)
            .expect("removing primary via secondary service should be a no-op");

        let worktrees = list_worktrees(&secondary_service).expect("list");
        assert_eq!(
            worktrees.len(),
            2,
            "primary and secondary should still be present",
        );
        assert!(temp.path.exists(), "primary workdir must still exist");
        assert!(wt_path.exists(), "secondary workdir must still exist");
    }
    #[test]
    fn adding_worktree_preserves_offline_locked_peer() {
        let (temp, repo) = init_test_repo("audit_locked_offline");
        let main = repo.head().unwrap().shorthand().unwrap().to_owned();
        let mut service = GitService::open(temp.path_str()).unwrap();
        let loc = tempfile::tempdir().unwrap();
        let first = loc.path().join("mount").join("topic");
        let second = loc.path().join("elsewhere").join("topic");
        let offline = loc.path().join("offline");
        service.add_worktree(&first, Some("first"), &main).unwrap();
        let old = repo.find_worktree("topic").unwrap();
        old.lock(Some("removable device")).unwrap();
        std::fs::rename(first.parent().unwrap(), &offline).unwrap();
        let peer = list_worktrees(&service)
            .unwrap()
            .into_iter()
            .find(|tree| !tree.is_primary)
            .unwrap();
        assert_eq!(peer.branch_name, "first");
        assert_eq!(
            peer.head_hash,
            repo.head().unwrap().target().unwrap().to_string()
        );
        assert!(peer.is_locked && !peer.is_prunable);
        assert!(service.checkout_branch("first").is_err());
        assert_eq!(repo.head().unwrap().shorthand(), Some(main.as_str()));
        let status = service.add_worktree(&second, Some("second"), &main);
        assert!(status.is_err());
        std::fs::rename(&offline, first.parent().unwrap()).unwrap();
        let restored = git2::Repository::open(&first).unwrap();
        assert_eq!(restored.head().unwrap().shorthand(), Some("first"));
        assert!(matches!(
            old.is_locked().unwrap(),
            git2::WorktreeLockStatus::Locked(_)
        ));
    }

    #[test]
    fn dirty_worktree_removal_preserves_untracked_and_tracked_files() {
        let (temp, repo) = init_test_repo("audit_remove_dirty");
        let name = repo.head().unwrap().shorthand().unwrap().to_owned();
        let service = GitService::open(temp.path_str()).unwrap();
        let other = tempfile::tempdir().unwrap();
        let wt = other.path().join("topic");
        service.add_worktree(&wt, Some("topic"), &name).unwrap();
        crate::services::test_support::write_file(&wt, "tracked.txt", "unsaved tracked\n");
        crate::services::test_support::write_file(&wt, "draft", "unsaved draft\n");
        let original = repo.find_worktree("topic").unwrap();
        original.lock(Some("keep drive")).unwrap();
        assert!(service.remove_worktree(&wt).is_err());
        assert_eq!(std::fs::read(wt.join("draft")).unwrap(), b"unsaved draft\n");
        assert_eq!(
            std::fs::read(wt.join("tracked.txt")).unwrap(),
            b"unsaved tracked\n"
        );
        assert_eq!(
            original.is_locked().unwrap(),
            git2::WorktreeLockStatus::Locked(Some("keep drive".into()))
        );
    }
}
