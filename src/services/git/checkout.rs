use git2::{BranchType, Oid};

use super::autostash::{maybe_stash_workdir, restore_stash};
use super::helpers::{
    command_dir, find_branch_or, find_commit_or, find_reference_or, process_output_detail,
    wrap_git2_error,
};
use super::hooks::{self, PostHook};
use super::process::{spawn_git_command, spawn_git_command_with_timeout};
use super::GitService;
use crate::services::git_error::GitError;

pub(super) enum CheckoutRemoteBranchResult {
    Success,
    LocalBranchConflict {
        branch_name: String,
        remote_ref: String,
        different_upstream: Option<String>,
    },
}

pub(super) fn checkout_remote_branch(
    service: &mut GitService,
    branch_name: &str,
) -> Result<CheckoutRemoteBranchResult, GitError> {
    let branch_name = branch_name.trim();

    let (remote_ref, remote_oid) = resolve_remote_branch_input(service, branch_name)?
        .ok_or_else(|| GitError::RemoteBranchNotFound(branch_name.to_string()))?;
    let remote_branch_name =
        super::refs::split_tracking_ref(&remote_ref, service.repo.remotes().ok().as_ref())
            .map(|(_, branch)| branch.to_owned())
            .ok_or_else(|| GitError::RemoteBranchNotFound(remote_ref.clone()))?;

    // If a local branch is already tracking this remote ref (possibly under a
    // different name, e.g. after a remote rename), treat the checkout as if
    // the user had clicked that local's upstream — reuse the tracking local.
    let effective_local_name =
        local_tracking_name_for(service, &remote_ref)?.unwrap_or(remote_branch_name);
    let branch_name = effective_local_name.as_str();

    if service
        .repo
        .find_branch(branch_name, BranchType::Local)
        .is_err()
    {
        checkout_new_tracking_branch(service, branch_name, &remote_ref, remote_oid)?;
        return Ok(CheckoutRemoteBranchResult::Success);
    }

    let local_oid = {
        let local = find_branch_or(&service.repo, branch_name, BranchType::Local)?;
        let local_ref = format!("refs/heads/{branch_name}");
        let selected = format!("refs/remotes/{remote_ref}");
        if let Ok(upstream) = service.repo.branch_upstream_name(&local_ref) {
            if let Some(other) = upstream.as_str().filter(|name| *name != selected) {
                let other = other
                    .strip_prefix("refs/remotes/")
                    .or_else(|| other.strip_prefix("refs/heads/"))
                    .unwrap_or(other);
                return Ok(CheckoutRemoteBranchResult::LocalBranchConflict {
                    branch_name: branch_name.to_owned(),
                    remote_ref,
                    different_upstream: Some(other.to_owned()),
                });
            }
        }
        local.get().target().ok_or_else(|| {
            GitError::ReferenceBroken(format!("local branch '{}' has no target", branch_name))
        })?
    };

    if local_oid == remote_oid {
        checkout_branch(service, branch_name)?;
        return Ok(CheckoutRemoteBranchResult::Success);
    }

    let remote_ahead_of_local = super::helpers::is_ancestor(&service.repo, local_oid, remote_oid)?;

    if remote_ahead_of_local {
        checkout_remote_tip(service, branch_name, remote_oid, "fast-forward")?;
        Ok(CheckoutRemoteBranchResult::Success)
    } else {
        Ok(CheckoutRemoteBranchResult::LocalBranchConflict {
            branch_name: branch_name.to_string(),
            remote_ref,
            different_upstream: None,
        })
    }
}

pub(super) fn create_branch_from_remote_ref_and_checkout(
    service: &mut GitService,
    new_name: &str,
    remote_ref: &str,
) -> Result<(), GitError> {
    let new_name = new_name.trim();
    if new_name.is_empty() {
        return Err(GitError::EmptyBranchName);
    }

    let (remote_ref, remote_oid) = resolve_remote_ref_oid(service, remote_ref)?;
    checkout_new_tracking_branch(service, new_name, &remote_ref, remote_oid)
}

pub(super) fn reset_branch_to_remote_and_checkout(
    service: &mut GitService,
    branch_name: &str,
    remote_ref: &str,
) -> Result<(), GitError> {
    let (_, remote_oid) = resolve_remote_ref_oid(service, remote_ref)?;
    checkout_remote_tip(service, branch_name, remote_oid, "reset")
}

pub(super) fn create_branch_at_commit(
    service: &mut GitService,
    branch_name: &str,
    commit_hash: &str,
) -> Result<(), GitError> {
    let branch_name = branch_name.trim();
    if branch_name.is_empty() {
        return Err(GitError::EmptyBranchName);
    }

    if !git2::Branch::name_is_valid(branch_name).unwrap_or(false) {
        return Err(GitError::InvalidBranchName(branch_name.into()));
    }

    let oid = git2::Oid::from_str(commit_hash)
        .map_err(|e| GitError::Other(format!("invalid commit hash: {e}")))?;
    let target_oid = find_commit_or(&service.repo, oid)?;

    if service
        .repo
        .find_branch(branch_name, BranchType::Local)
        .is_ok()
    {
        return Err(GitError::BranchAlreadyExists(branch_name.to_string()));
    }

    super::worktrees::ensure_branch_available(service, branch_name, false)?;
    service
        .repo
        .branch(branch_name, &target_oid, false)
        .map_err(|e| wrap_git2_error(&format!("create branch '{branch_name}'"), e))?;

    Ok(())
}

pub(super) fn delete_branch(
    service: &mut GitService,
    branch_name: &str,
    is_remote: bool,
    force: bool,
) -> Result<(), GitError> {
    let branch_name = branch_name.trim();
    if branch_name.is_empty() {
        return Err(GitError::EmptyBranchName);
    }

    if !is_remote && current_branch_name(service).as_deref() == Some(branch_name) {
        return Err(GitError::CantDeleteHead(branch_name.to_string()));
    }

    if is_remote {
        let (remote_ref, _) = resolve_remote_branch_input(service, branch_name)?
            .ok_or_else(|| GitError::RemoteBranchNotFound(branch_name.to_string()))?;
        delete_remote_branch_ref(service, &remote_ref)
    } else {
        ensure_branch_not_in_other_worktree(service, branch_name)?;
        find_branch_or(&service.repo, branch_name, BranchType::Local)?;
        // Native Git checks the effective upstream/HEAD ancestry and handles
        // reflogs and tracking configuration with the reference deletion.
        let flag = if force { "-D" } else { "-d" };
        let output = spawn_git_command(
            &command_dir(&service.repo)?,
            &["branch", flag, "--", branch_name],
            "delete branch",
        )?;
        if output.status.success() {
            Ok(())
        } else {
            Err(GitError::Other(process_output_detail(&output)))
        }
    }
}

pub(super) fn rename_branch(
    service: &mut GitService,
    old_name: &str,
    new_name: &str,
    is_remote: bool,
) -> Result<(), GitError> {
    let old_name = old_name.trim();
    let new_name = new_name.trim();

    if old_name.is_empty() {
        return Err(GitError::EmptyBranchName);
    }
    if new_name.is_empty() {
        return Err(GitError::EmptyBranchName);
    }

    if !is_remote && current_branch_name(service).as_deref() == Some(old_name) {
        return Err(GitError::CantRenameHead(old_name.to_string()));
    }

    if is_remote {
        let (remote_ref, _) = resolve_remote_branch_input(service, old_name)?
            .ok_or_else(|| GitError::RemoteBranchNotFound(old_name.to_string()))?;

        rename_remote_branch(service, &remote_ref, new_name)?;
    } else {
        ensure_branch_not_in_other_worktree(service, old_name)?;
        super::worktrees::ensure_branch_available(service, new_name, false)?;
        let mut branch = find_branch_or(&service.repo, old_name, BranchType::Local)?;
        branch
            .rename(new_name, false)
            .map_err(|e| wrap_git2_error(&format!("rename '{old_name}' to '{new_name}'"), e))?;
    }

    Ok(())
}

pub(super) fn delete_branch_all(
    service: &mut GitService,
    branch_name: &str,
    selected_remote: Option<&str>,
) -> Result<(), GitError> {
    let branch_name = branch_name.trim();
    if branch_name.is_empty() {
        return Err(GitError::EmptyBranchName);
    }
    let repo = &service.repo;
    let local_ref = format!("refs/heads/{branch_name}");
    let mut local = find_branch_or(repo, branch_name, BranchType::Local)?;
    if current_branch_name(service).as_deref() == Some(branch_name) {
        return Err(GitError::CantDeleteHead(branch_name.to_owned()));
    }
    ensure_branch_not_in_other_worktree(service, branch_name)?;
    let upstream = repo.branch_upstream_name(&local_ref).ok();
    let target = match selected_remote
        .or_else(|| upstream.as_ref()?.as_str()?.strip_prefix("refs/remotes/"))
    {
        Some(exact) => Some(
            resolve_exact_remote_ref(service, exact)?
                .ok_or_else(|| GitError::RemoteBranchNotFound(exact.to_owned()))?
                .0,
        ),
        None => {
            let mut candidates = matching_remote_branch_refs(service, branch_name)?;
            if candidates.len() > 1 {
                return Err(GitError::Other(format!(
                    "select a remote branch for '{branch_name}'; multiple remotes match"
                )));
            }
            candidates.pop()
        }
    };
    if let Some(remote_ref) = target {
        delete_remote_branch_ref(service, &remote_ref)?;
    }
    // The branch handle carries the original target. libgit2 checks it
    // again when deleting the ref and removes the branch's configuration.
    local
        .delete()
        .map_err(|e| wrap_git2_error("delete local branch", e))
}

pub(super) fn checkout_branch(service: &mut GitService, branch_name: &str) -> Result<(), GitError> {
    let branch_name = branch_name.trim();
    if branch_name.is_empty() {
        return Err(GitError::EmptyBranchName);
    }

    let previous_branch = current_branch_name(service);
    if previous_branch.as_deref() == Some(branch_name) {
        return Ok(());
    }

    ensure_checkout_available(service, branch_name)?;
    let reference = format!("refs/heads/{branch_name}");
    let target = match service.repo.refname_to_id(&reference) {
        Ok(id) => id,
        Err(e) if e.code() == git2::ErrorCode::NotFound => {
            let (remote, id) = resolve_remote_branch_by_short_name(service, branch_name)?
                .ok_or_else(|| GitError::BranchNotFound(branch_name.into()))?;
            return checkout_new_tracking_branch(service, branch_name, &remote, id);
        }
        Err(e) => return Err(wrap_git2_error("read checkout target", e)),
    };
    let previous = switch_with_stash(service, branch_name, Some(target), target, "checkout")?;
    run_post_checkout(service, previous);
    Ok(())
}

/// Run the post-checkout hook for a branch checkout that moved HEAD away from
/// `previous`. libgit2 does not run hooks, git would.
fn run_post_checkout(service: &GitService, previous: git2::Oid) {
    let current = hooks::head_commit(&service.repo);
    hooks::run(
        &service.repo,
        PostHook::Checkout {
            previous,
            current,
            branch_checkout: true,
        },
    );
}

pub(super) fn current_branch_name(service: &GitService) -> Option<String> {
    match service.repo.head() {
        Ok(head) if head.is_branch() => head.shorthand().map(str::to_owned),
        Err(error) if error.code() == git2::ErrorCode::UnbornBranch => {
            let head = service.repo.find_reference("HEAD").ok()?;
            head.symbolic_target()?
                .strip_prefix("refs/heads/")
                .map(str::to_owned)
        }
        _ => None,
    }
}

pub(super) fn workdir_has_changes(service: &GitService) -> Result<bool, GitError> {
    let output = spawn_git_command(
        &command_dir(&service.repo)?,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
        "inspect worktree status",
    )?;
    if output.status.success() {
        Ok(!output.stdout.is_empty())
    } else {
        Err(GitError::Other(process_output_detail(&output)))
    }
}

fn ensure_checkout_available(service: &GitService, branch_name: &str) -> Result<(), GitError> {
    if super::sequencer::operation_in_progress(&service.repo) {
        return Err(GitError::Other(
            "finish the current repository operation before switching or moving branches".into(),
        ));
    }
    ensure_branch_not_in_other_worktree(service, branch_name)
}

fn ensure_branch_not_in_other_worktree(
    service: &GitService,
    branch_name: &str,
) -> Result<(), GitError> {
    super::worktrees::ensure_branch_available(service, branch_name, true)
}

fn resolve_remote_branch_input(
    service: &GitService,
    remote_ref_or_branch_name: &str,
) -> Result<Option<(String, git2::Oid)>, GitError> {
    let input = remote_ref_or_branch_name.trim();
    let (candidate, is_qualified_ref) = remote_ref_candidate(input);

    if let Some(source) = resolve_exact_remote_ref(service, candidate)? {
        return Ok(Some(source));
    }

    if is_qualified_ref {
        return Ok(None);
    }

    resolve_remote_branch_by_short_name(service, candidate)
}

fn resolve_remote_branch_by_short_name(
    service: &GitService,
    branch_name: &str,
) -> Result<Option<(String, git2::Oid)>, GitError> {
    let mut matches = Vec::new();

    let remotes = service.repo.remotes().ok();
    if let Ok(branches) = service.repo.branches(Some(BranchType::Remote)) {
        for branch_result in branches.flatten() {
            let (branch, _) = branch_result;
            let full_name = match branch.name() {
                Ok(Some(name)) if branch.get().symbolic_target_bytes().is_none() => {
                    name.to_string()
                }
                _ => continue,
            };
            let Some((_, short_name)) =
                super::refs::split_tracking_ref(&full_name, remotes.as_ref())
            else {
                continue;
            };
            if short_name != branch_name {
                continue;
            }

            let Some(target_oid) = branch.get().target() else {
                continue;
            };
            matches.push((full_name, target_oid));
        }
    }

    if matches.is_empty() {
        return Ok(None);
    }

    if matches.len() == 1 {
        return Ok(matches.into_iter().next());
    }

    let options = matches
        .iter()
        .map(|(full_name, _)| full_name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Err(GitError::Other(format!(
        "branch '{}' matches multiple remote refs: {}; use an exact remote ref",
        branch_name, options
    )))
}

fn resolve_exact_remote_ref(
    service: &GitService,
    remote_ref: &str,
) -> Result<Option<(String, git2::Oid)>, GitError> {
    if remote_ref.is_empty() || !remote_ref.contains('/') {
        return Ok(None);
    }

    let branch = match service.repo.find_branch(remote_ref, BranchType::Remote) {
        Ok(branch) => branch,
        Err(e) if e.code() == git2::ErrorCode::NotFound => return Ok(None),
        Err(e) => {
            return Err(wrap_git2_error(
                &format!("find remote branch '{remote_ref}'"),
                e,
            ));
        }
    };

    if branch.get().symbolic_target_bytes().is_some() {
        return Ok(None);
    }
    let target_oid = branch.get().target().ok_or_else(|| {
        GitError::ReferenceBroken(format!("remote branch '{}' has no target", remote_ref))
    })?;

    Ok(Some((remote_ref.to_string(), target_oid)))
}

fn resolve_remote_ref_oid(
    service: &GitService,
    remote_ref: &str,
) -> Result<(String, git2::Oid), GitError> {
    resolve_remote_branch_input(service, remote_ref)?
        .ok_or_else(|| GitError::RemoteBranchNotFound(remote_ref.trim().to_string()))
}

fn remote_ref_candidate(input: &str) -> (&str, bool) {
    match input.strip_prefix("refs/remotes/") {
        Some(remote_ref) => (remote_ref, true),
        None => (input, false),
    }
}

/// Find the name of a local branch whose upstream is `remote_ref` (e.g.
/// "origin/other-branch"). Returns the local short name if found.
fn local_tracking_name_for(
    service: &GitService,
    remote_ref: &str,
) -> Result<Option<String>, GitError> {
    let mut matching = Vec::new();
    let branches = service
        .repo
        .branches(Some(BranchType::Local))
        .map_err(|e| wrap_git2_error("list local branches", e))?;

    for branch_result in branches {
        let (branch, _) =
            branch_result.map_err(|e| wrap_git2_error("iterate local branches", e))?;

        let upstream = match branch.upstream() {
            Ok(upstream) => upstream,
            Err(_) => continue,
        };
        let upstream_name = match upstream.name() {
            Ok(Some(name)) => name.to_string(),
            _ => continue,
        };
        if upstream_name != remote_ref {
            continue;
        }
        if let Ok(Some(local_name)) = branch.name() {
            if branch.is_head() {
                return Ok(Some(local_name.to_owned()));
            }
            matching.push(local_name.to_owned());
        }
    }

    if matching.len() > 1 {
        let worktrees = super::worktrees::list_worktrees(service)?;
        matching.retain(|name| !worktrees.iter().any(|wt| &wt.branch_name == name));
        if matching.len() > 1 {
            return Err(GitError::Other(format!(
                "multiple local branches track '{remote_ref}': {}. Select a local branch to check out.", matching.join(", ")
            )));
        }
        if matching.is_empty() {
            return Err(GitError::Other(format!(
                "all local branches tracking '{remote_ref}' are checked out in other worktrees"
            )));
        }
    }
    Ok(matching.pop())
}

/// Create the new remote head and remove the old one in one push. Both
/// leases refer to the state the user selected when initiating the rename.
fn rename_remote_branch(
    service: &GitService,
    remote_ref: &str,
    new_name: &str,
) -> Result<(), GitError> {
    if !git2::Branch::name_is_valid(new_name).unwrap_or(false) {
        return Err(GitError::InvalidBranchName(new_name.into()));
    }
    let tracking_ref = format!("refs/remotes/{remote_ref}");
    let reference = find_reference_or(&service.repo, &tracking_ref)?;
    let tip = reference
        .target()
        .ok_or_else(|| GitError::ReferenceBroken(tracking_ref.clone()))?;
    let (remote_name, old_ref) = remote_branch_destination(service, remote_ref)?
        .ok_or_else(|| GitError::RemoteBranchNotFound(remote_ref.into()))?;
    let new_ref = format!("refs/heads/{new_name}");
    if old_ref == new_ref {
        return Ok(());
    }
    let fetch_updates = renamed_fetch_specs(service, &remote_name, &old_ref, &new_ref)?;
    let repo_dir = command_dir(&service.repo)?;
    let tracking_locals = local_branches_tracking(service, &tracking_ref)?;
    let output = spawn_git_command_with_timeout(
        &repo_dir,
        &[
            "push",
            "--atomic",
            &format!("--force-with-lease={old_ref}:{tip}"),
            &format!("--force-with-lease={new_ref}:"),
            "--",
            &remote_name,
            &format!("{tip}:{new_ref}"),
            &format!(":{old_ref}"),
        ],
        "rename remote branch",
        std::time::Duration::from_secs(300),
    )?;
    if !output.status.success() {
        return Err(GitError::Other(format!(
            "remote rename failed: {}",
            process_output_detail(&output)
        )));
    }
    for update in fetch_updates {
        // Replace the exact configured value; keep unrelated mappings and
        // their order, including branches added to a single-branch clone.
        let output = spawn_git_command(
            &repo_dir,
            &[
                "config",
                "--local",
                "--fixed-value",
                "--replace-all",
                &format!("remote.{remote_name}.fetch"),
                &update.replacement,
                &update.original,
            ],
            "update renamed branch fetch mapping",
        )?;
        if !output.status.success() {
            return Err(GitError::Other(format!(
                "remote branch renamed but its fetch mapping could not be updated: {}",
                process_output_detail(&output)
            )));
        }
        if let Some(destination) = update.tracking_ref {
            // The push had only the old mapping available. Publish the
            // confirmed tip when it did not create its new tracking ref.
            match service.repo.find_reference(&destination) {
                Ok(_) => (),
                Err(e) if e.code() == git2::ErrorCode::NotFound => {
                    service
                        .repo
                        .reference(&destination, tip, false, "remote rename")
                        .map_err(|e| {
                            wrap_git2_error("remote renamed but could not create tracking ref", e)
                        })?;
                }
                Err(e) => return Err(wrap_git2_error("inspect renamed tracking ref", e)),
            }
        }
    }
    let mut config = service
        .repo
        .config()
        .map_err(|e| wrap_git2_error("open config", e))?;
    for local in tracking_locals {
        config
            .set_str(&format!("branch.{local}.merge"), &new_ref)
            .map_err(|e| {
                wrap_git2_error("remote renamed but failed to update local upstream", e)
            })?;
    }
    Ok(())
}

struct FetchSpecUpdate {
    original: String,
    replacement: String,
    tracking_ref: Option<String>,
}

/// Single-branch clones fetch an exact source. Move that source along
/// with its branch and preserve a deliberately different local alias.
fn renamed_fetch_specs(
    service: &GitService,
    remote_name: &str,
    old_ref: &str,
    new_ref: &str,
) -> Result<Vec<FetchSpecUpdate>, GitError> {
    let remote = service
        .repo
        .find_remote(remote_name)
        .map_err(|e| wrap_git2_error("read remote fetch mappings", e))?;
    let old_name = old_ref.strip_prefix("refs/heads/").unwrap_or(old_ref);
    let new_name = new_ref.strip_prefix("refs/heads/").unwrap_or(new_ref);
    let conventional = format!("refs/remotes/{remote_name}/{old_name}");
    let mut updates = Vec::new();
    for spec in remote
        .refspecs()
        .filter(|s| s.direction() == git2::Direction::Fetch && s.src() == Some(old_ref))
    {
        let old = spec
            .str()
            .ok_or_else(|| GitError::Other("fetch mapping is not UTF-8".into()))?;
        let mut new = format!("{}{new_ref}", if spec.is_force() { "+" } else { "" });
        let mut tracking = None;
        if let Some(dst) = spec.dst().filter(|d| !d.is_empty()) {
            let dst = if dst == conventional {
                format!("refs/remotes/{remote_name}/{new_name}")
            } else {
                dst.to_owned()
            };
            new.push(':');
            new.push_str(&dst);
            if dst.starts_with("refs/remotes/") {
                tracking = Some(dst);
            }
        }
        updates.push(FetchSpecUpdate {
            original: old.to_owned(),
            replacement: new,
            tracking_ref: tracking,
        });
    }
    Ok(updates)
}

fn local_branches_tracking(
    service: &GitService,
    tracking_ref: &str,
) -> Result<Vec<String>, GitError> {
    let mut locals = Vec::new();
    for entry in service
        .repo
        .branches(Some(BranchType::Local))
        .map_err(|e| wrap_git2_error("list local branches", e))?
    {
        let (branch, _) = entry.map_err(|e| wrap_git2_error("read local branch", e))?;
        let Some(name) = branch.get().name() else {
            continue;
        };
        if service
            .repo
            .branch_upstream_name(name)
            .is_ok_and(|buf| buf.as_str() == Some(tracking_ref))
        {
            locals.push(name.strip_prefix("refs/heads/").unwrap_or(name).to_owned());
        }
    }
    Ok(locals)
}

fn matching_remote_branch_refs(
    service: &GitService,
    branch_name: &str,
) -> Result<Vec<String>, GitError> {
    let mut matches = Vec::new();

    let remotes = service.repo.remotes().ok();
    if let Ok(branches) = service.repo.branches(Some(BranchType::Remote)) {
        for branch_result in branches {
            let (branch, _) =
                branch_result.map_err(|e| wrap_git2_error("iterate remote branches", e))?;
            let full_name = match branch.name() {
                Ok(Some(name)) if branch.get().symbolic_target_bytes().is_none() => {
                    name.to_string()
                }
                _ => continue,
            };

            if super::refs::split_tracking_ref(&full_name, remotes.as_ref())
                .map(|(_, short_name)| short_name == branch_name)
                .unwrap_or(false)
            {
                matches.push(full_name);
            }
        }
    }

    Ok(matches)
}

/// Reverse the configured fetch refspec to find the real name on the server.
fn remote_branch_destination(
    service: &GitService,
    remote_ref: &str,
) -> Result<Option<(String, String)>, GitError> {
    let tracking_ref = format!("refs/remotes/{remote_ref}");
    let remote_name = match service.repo.branch_remote_name(&tracking_ref) {
        Ok(name) => name,
        Err(error) if error.code() == git2::ErrorCode::NotFound => return Ok(None),
        Err(error) => return Err(wrap_git2_error("find tracking remote", error)),
    };
    let remote_name = remote_name
        .as_str()
        .ok_or_else(|| GitError::Other("remote name is not UTF-8".into()))?;
    let remote = service
        .repo
        .find_remote(remote_name)
        .map_err(|e| wrap_git2_error("find remote", e))?;
    let old_ref = remote
        .refspecs()
        .find(|spec| spec.direction() == git2::Direction::Fetch && spec.dst_matches(&tracking_ref))
        .ok_or_else(|| GitError::RemoteBranchNotFound(remote_ref.into()))?
        .rtransform(&tracking_ref)
        .map_err(|e| wrap_git2_error("resolve remote branch", e))?;
    let old_ref = old_ref
        .as_str()
        .filter(|name| name.starts_with("refs/heads/"))
        .ok_or_else(|| GitError::RemoteBranchNotFound(remote_ref.into()))?;
    Ok(Some((remote_name.to_owned(), old_ref.to_owned())))
}

fn delete_remote_branch_ref(service: &GitService, remote_ref: &str) -> Result<(), GitError> {
    if let Some((remote, head_ref)) = remote_branch_destination(service, remote_ref)? {
        push_delete_remote_branch(service, &remote, &head_ref)?;
    }
    delete_remote_tracking_branch_ref(service, remote_ref)
}

fn push_delete_remote_branch(
    service: &GitService,
    remote_name: &str,
    remote_head_ref: &str,
) -> Result<(), GitError> {
    let repo_dir = command_dir(&service.repo)?;
    let remote_branch_name = remote_head_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(remote_head_ref);
    let refspec = format!(":{remote_head_ref}");
    let op = format!("push delete {remote_name}/{remote_branch_name}");
    let output = spawn_git_command_with_timeout(
        &repo_dir,
        &["push", "--", remote_name, &refspec],
        &op,
        std::time::Duration::from_secs(300),
    )
    .map_err(|e| GitError::RemoteDeleteFailed {
        remote: remote_name.to_string(),
        branch: remote_branch_name.to_string(),
        reason: e.to_string(),
    })?;

    if output.status.success() {
        return Ok(());
    }

    Err(GitError::RemoteDeleteFailed {
        remote: remote_name.to_string(),
        branch: remote_branch_name.to_string(),
        reason: process_output_detail(&output),
    })
}

fn delete_remote_tracking_branch_ref(
    service: &GitService,
    remote_ref: &str,
) -> Result<(), GitError> {
    let Ok(mut branch) = service.repo.find_branch(remote_ref, BranchType::Remote) else {
        return Ok(());
    };

    branch
        .delete()
        .map_err(|e| wrap_git2_error(&format!("delete remote branch '{remote_ref}'"), e))
}

fn same_checkout_tree(repo: &git2::Repository, a: Oid, b: Oid) -> Result<bool, GitError> {
    if a == b {
        return Ok(true);
    }
    // The old id can also be the empty tree when checking out from an unborn branch.
    let tree = |id| {
        let out = spawn_git_command(
            &command_dir(repo)?,
            &["rev-parse", "--verify", &format!("{id}^{{tree}}")],
            "resolve checkout tree",
        )?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(GitError::Other(process_output_detail(&out)))
        }
    };
    Ok(tree(a)? == tree(b)?)
}

/// Lock the refs before updating the index or writing files. Native Git's
/// two-tree checkout honors sparse-checkout and configured checkout filters.
fn checkout_tip(
    service: &GitService,
    branch: &str,
    expected: Option<Oid>,
    target: Oid,
    operation: &str,
) -> Result<(), GitError> {
    let repo = &service.repo;
    let destination = format!("refs/heads/{branch}");
    let mut tx = repo
        .transaction()
        .map_err(|e| wrap_git2_error("start checkout", e))?;
    tx.lock_ref("HEAD")
        .and_then(|_| tx.lock_ref(&destination))
        .map_err(|e| wrap_git2_error("lock checkout refs", e))?;
    let head = repo
        .find_reference("HEAD")
        .map_err(|e| wrap_git2_error("read current branch", e))?;
    let current = head.symbolic_target();
    if let Some(current) = current.filter(|name| *name != destination) {
        tx.lock_ref(current)
            .map_err(|e| wrap_git2_error("lock current branch", e))?;
    }
    let actual = match repo.refname_to_id(&destination) {
        Ok(id) => Some(id),
        Err(e) if e.code() == git2::ErrorCode::NotFound => None,
        Err(e) => return Err(wrap_git2_error("read destination branch", e)),
    };
    if actual != expected {
        return Err(GitError::Other(format!(
            "branch '{branch}' changed during checkout"
        )));
    }
    let old_id = match repo.head() {
        Ok(head) => head.peel_to_commit().map(|commit| commit.id()),
        Err(e) if e.code() == git2::ErrorCode::UnbornBranch => {
            repo.treebuilder(None).and_then(|tree| tree.write())
        }
        Err(e) => Err(e),
    }
    .map_err(|e| wrap_git2_error("read previous checkout", e))?;
    let old = old_id.to_string();
    let previous = current
        .and_then(|name| name.strip_prefix("refs/heads/"))
        .unwrap_or(&old);
    let message = format!("checkout: moving from {previous} to {branch}");
    if expected != Some(target) {
        tx.set_target(&destination, target, None, operation)
            .map_err(|e| wrap_git2_error("prepare branch update", e))?;
    }
    if current != Some(&destination) {
        tx.set_symbolic_target("HEAD", &destination, None, &message)
            .map_err(|e| wrap_git2_error("prepare checkout", e))?;
        if expected.is_none() {
            prepare_new_branch_reflogs(repo, &mut tx, &destination, target, &message, operation)
                .map_err(|e| wrap_git2_error("prepare checkout reflogs", e))?;
        }
    }
    let new = target.to_string();
    let dir = command_dir(repo)?;
    let finish = || {
        tx.commit()
            .map_err(|e| wrap_git2_error("finish checkout", e))
    };
    if same_checkout_tree(repo, old_id, target)? {
        return finish();
    }
    let update = |dry_run: bool| {
        let mut args = vec!["read-tree", "--no-recurse-submodules", "-m", "-u"];
        if dry_run {
            args.push("-n");
        }
        args.extend([old.as_str(), new.as_str()]);
        let output = spawn_git_command(&dir, &args, "check out tree")?;
        if output.status.success() {
            Ok(())
        } else {
            Err(GitError::CheckoutFailed {
                branch: branch.into(),
                reason: process_output_detail(&output),
            })
        }
    };
    update(true)?;
    super::checkout_backup::with_backup(repo, &old, &new, || update(false), finish)
}

// The transaction may publish HEAD before the new branch. Record the
// switch while HEAD's reflog still ends at the previous commit.
fn prepare_new_branch_reflogs(
    repo: &git2::Repository,
    tx: &mut git2::Transaction<'_>,
    branch: &str,
    target: Oid,
    checkout: &str,
    operation: &str,
) -> Result<(), git2::Error> {
    let auto_log = repo
        .config()?
        .get_bool("core.logallrefupdates")
        .unwrap_or(!repo.is_bare());
    let sig = repo
        .signature()
        .or_else(|_| git2::Signature::now("Git Leviathan", "git-leviathan@example.invalid"))?;
    for (name, reason) in [("HEAD", checkout), (branch, operation)] {
        if auto_log || repo.reference_has_log(name)? {
            let mut log = repo.reflog(name)?;
            log.append(target, &sig, Some(reason))?;
            tx.set_reflog(name, log)?;
        }
    }
    Ok(())
}

/// Keep the new reference unborn until its index and working files are ready.
fn checkout_new_tracking_branch(
    service: &mut GitService,
    branch: &str,
    remote: &str,
    target: Oid,
) -> Result<(), GitError> {
    if !git2::Branch::name_is_valid(branch).unwrap_or(false) {
        return Err(GitError::InvalidBranchName(branch.into()));
    }
    ensure_checkout_available(service, branch)?;
    if service.repo.find_branch(branch, BranchType::Local).is_ok() {
        return Err(GitError::BranchAlreadyExists(branch.into()));
    }
    let (remote_name, merge_ref) = remote_branch_destination(service, remote)?
        .ok_or_else(|| GitError::RemoteBranchNotFound(remote.into()))?;

    // Stage both upstream keys before switching. A busy config or a failed
    // checkout must leave the branch, its worktree and its upstream together.
    let config = hooks::common_dir(&service.repo)
        .join("config")
        .canonicalize()
        .map_err(|e| GitError::Other(format!("locate repository config: {e}")))?;
    let mut name = config
        .file_name()
        .ok_or_else(|| GitError::Other("missing config filename".into()))?
        .to_owned();
    name.push(".lock");
    let lock = tempfile::Builder::new()
        .prefix(&name)
        .rand_bytes(0)
        .tempfile_in(config.parent().expect("config has a filename"))
        .map_err(|e| GitError::Other(format!("lock upstream configuration: {e}")))?;
    std::fs::copy(&config, lock.path())
        .map_err(|e| GitError::Other(format!("copy upstream configuration: {e}")))?;
    let mut prepared = git2::Config::open(lock.path())
        .map_err(|e| wrap_git2_error("open upstream configuration", e))?;
    prepared
        .set_str(&format!("branch.{branch}.remote"), &remote_name)
        .and_then(|_| prepared.set_str(&format!("branch.{branch}.merge"), &merge_ref))
        .map_err(|e| wrap_git2_error("prepare upstream configuration", e))?;
    drop(prepared);
    let previous = switch_with_stash(service, branch, None, target, "checkout")?;
    let upstream = lock.persist(config);
    run_post_checkout(service, previous);
    upstream.map(|_| ()).map_err(|e| {
        GitError::Other(format!(
            "checked out '{branch}' but could not publish upstream configuration: {e}"
        ))
    })
}

fn checkout_remote_tip(
    service: &mut GitService,
    branch_name: &str,
    remote_oid: git2::Oid,
    operation: &str,
) -> Result<(), GitError> {
    ensure_checkout_available(service, branch_name)?;
    let expected = service
        .repo
        .refname_to_id(&format!("refs/heads/{branch_name}"))
        .map_err(|e| wrap_git2_error("read destination branch", e))?;
    if operation == "fast-forward"
        && expected != remote_oid
        && !super::helpers::is_ancestor(&service.repo, expected, remote_oid)?
    {
        return Err(GitError::Other("branch changed before fast-forward".into()));
    }
    let previous = switch_with_stash(service, branch_name, Some(expected), remote_oid, operation)?;
    run_post_checkout(service, previous);
    Ok(())
}

fn switch_with_stash(
    service: &mut GitService,
    branch: &str,
    expected: Option<Oid>,
    target: Oid,
    operation: &str,
) -> Result<Oid, GitError> {
    let previous = hooks::head_commit(&service.repo);
    let context = format!("{operation} to {branch}");
    let stash = if previous.is_zero() || same_checkout_tree(&service.repo, previous, target)? {
        None
    } else {
        maybe_stash_workdir(service, &context)?
    };
    let result = checkout_tip(service, branch, expected, target, operation);
    restore_stash(service, stash, &context);
    result.map(|()| previous)
}

#[derive(Debug, Clone, Copy)]
pub enum ResetMode {
    Soft,
    Mixed,
    Hard,
}

pub(super) fn reset_current_branch_to_commit(
    service: &mut GitService,
    commit_hash: &str,
    mode: ResetMode,
) -> Result<(), GitError> {
    let oid = git2::Oid::from_str(commit_hash)
        .map_err(|e| GitError::Other(format!("invalid commit hash: {e}")))?;
    let commit = find_commit_or(&service.repo, oid)?;
    let current = current_branch_name(service)
        .ok_or_else(|| GitError::Other("no current branch to reset".to_string()))?;

    let option = match mode {
        ResetMode::Soft => "--soft",
        ResetMode::Mixed => "--mixed",
        ResetMode::Hard => "--hard",
    };
    let output = spawn_git_command(
        &command_dir(&service.repo)?,
        &["reset", option, &commit.id().to_string()],
        "reset branch",
    )?;
    if output.status.success() {
        Ok(())
    } else {
        Err(GitError::ResetFailed {
            branch: current,
            reason: process_output_detail(&output),
        })
    }
}

pub(super) fn fast_forward_branch_to_branch(
    service: &mut GitService,
    source_branch: &str,
    target_branch: &str,
) -> Result<(), GitError> {
    let source_branch = source_branch.trim();
    let target_branch = target_branch.trim();
    if source_branch.is_empty() || target_branch.is_empty() {
        return Err(GitError::EmptyBranchName);
    }
    if source_branch == target_branch {
        return Err(GitError::Other(format!(
            "cannot fast-forward '{}' to itself",
            source_branch
        )));
    }

    let target_oid = find_branch_or(&service.repo, target_branch, BranchType::Local)?
        .get()
        .target()
        .ok_or_else(|| {
            GitError::ReferenceBroken(format!("branch '{}' has no target", target_branch))
        })?;
    let source_oid = find_branch_or(&service.repo, source_branch, BranchType::Local)?
        .get()
        .target()
        .ok_or_else(|| {
            GitError::ReferenceBroken(format!("branch '{}' has no target", source_branch))
        })?;

    if source_oid == target_oid {
        return Ok(());
    }

    let is_ancestor = super::helpers::is_ancestor(&service.repo, source_oid, target_oid)?;
    if !is_ancestor {
        return Err(GitError::FastForwardFailed {
            branch: source_branch.to_string(),
            reason: format!(
                "'{}' is not an ancestor of '{}'",
                source_branch, target_branch
            ),
        });
    }

    ensure_checkout_available(service, source_branch)?;
    let is_current = current_branch_name(service).as_deref() == Some(source_branch);

    if is_current {
        if workdir_has_changes(service)? {
            return Err(GitError::FastForwardFailed {
                branch: source_branch.to_string(),
                reason: "commit or stash your changes before fast-forwarding".to_string(),
            });
        }

        checkout_tip(
            service,
            source_branch,
            Some(source_oid),
            target_oid,
            "fast-forward",
        )?;
        hooks::run(&service.repo, PostHook::Merge { squash: false });
    } else {
        service
            .repo
            .reference_matching(
                &format!("refs/heads/{source_branch}"),
                target_oid,
                true,
                source_oid,
                &format!("fast-forward to {target_branch}"),
            )
            .map_err(|e| GitError::FastForwardFailed {
                branch: source_branch.into(),
                reason: e.to_string(),
            })?;
    }
    Ok(())
}
