use super::{
    checkout::remote_branch_destination,
    helpers::{command_dir, find_reference_or, process_output_detail, wrap_git2_error},
    process::spawn_git_command_with_timeout,
    GitService,
};
use crate::services::GitError;
use git2::BranchType;

/// Create the new remote head and remove the old one in one push. Both
/// leases refer to the state the user selected when initiating the rename.
pub(super) fn rename(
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
    let staged = prepare_rename_config(
        service,
        &remote_name,
        &new_ref,
        &fetch_updates,
        &tracking_locals,
    )?;
    let urls = super::push::remote_urls(service, &remote_name, true)?;
    let push = |destination: &str, from: &str, to: &str| {
        let output = spawn_git_command_with_timeout(
            &repo_dir,
            &[
                "push",
                "--atomic",
                &format!("--force-with-lease={from}:{tip}"),
                &format!("--force-with-lease={to}:"),
                "--",
                destination,
                &format!("{tip}:{to}"),
                &format!(":{from}"),
            ],
            "rename remote branch",
            std::time::Duration::from_secs(300),
        )?;
        if output.status.success() {
            Ok(())
        } else {
            Err(GitError::Other(format!(
                "remote rename failed: {}",
                process_output_detail(&output)
            )))
        }
    };
    if urls.len() > 1 {
        // A named multi-URL push updates local tracking refs as soon as the
        // first endpoint accepts it. Keep those refs until every endpoint
        // agrees so a later server rejection can be retried from the same row.
        let pending = pending_destinations(&repo_dir, &urls, &old_ref, &new_ref, tip)?;
        let tracking = prepare_tracking_refs(
            service,
            &remote_name,
            &old_ref,
            &new_ref,
            tip,
            &fetch_updates,
        )?;
        for (index, url) in pending.iter().enumerate() {
            if let Err(failure) = push(url, &old_ref, &new_ref) {
                let mut restored = 0;
                for completed in pending[..index].iter().rev() {
                    if push(completed, &new_ref, &old_ref).is_ok() {
                        restored += 1;
                    }
                }
                let detail = if index == 0 {
                    "The local tracking branch is available for retry.".to_owned()
                } else if restored == index {
                    "Earlier pushes in this attempt have been rolled back.".to_owned()
                } else {
                    format!(
                        "{} destination(s) already use the new name. Retry the rename to finish.",
                        index - restored
                    )
                };
                return Err(GitError::Other(format!("{failure}. {detail}")));
            }
        }
        tracking
            .commit()
            .map_err(|e| wrap_git2_error("publish renamed tracking refs", e))?;
    } else {
        push(&remote_name, &old_ref, &new_ref)?;
    }
    for update in fetch_updates {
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
    if let Some(config) = staged {
        config.publish()?;
    }
    Ok(())
}

fn pending_destinations<'a>(
    repo_dir: &str,
    urls: &'a [String],
    old_ref: &str,
    new_ref: &str,
    tip: git2::Oid,
) -> Result<Vec<&'a String>, GitError> {
    let mut pending = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for url in urls.iter().filter(|url| seen.insert(*url)) {
        let out = spawn_git_command_with_timeout(
            repo_dir,
            &["ls-remote", "--refs", "--", url, old_ref, new_ref],
            "check branch rename destination",
            std::time::Duration::from_secs(300),
        )?;
        if !out.status.success() {
            return Err(GitError::Other(process_output_detail(&out)));
        }
        let listing = String::from_utf8_lossy(&out.stdout);
        let advertised: std::collections::HashMap<_, _> = listing
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .map(|(id, name)| (name, id))
            .collect();
        let id = tip.to_string();
        match (advertised.get(old_ref).copied(), advertised.get(new_ref).copied()) {
                (Some(old), None) if old == id => pending.push(url),
                (None, Some(new)) if new == id => (),
                _ => return Err(GitError::Other(format!("a push destination has different revisions for '{old_ref}' or '{new_ref}'. Refresh the remote before renaming."))),
            }
    }
    Ok(pending)
}

fn prepare_tracking_refs<'a>(
    service: &'a GitService,
    remote_name: &str,
    old_ref: &str,
    new_ref: &str,
    tip: git2::Oid,
    fetch_updates: &[FetchSpecUpdate],
) -> Result<git2::Transaction<'a>, GitError> {
    let remote = service
        .repo
        .find_remote(remote_name)
        .map_err(|e| wrap_git2_error("find remote fetch mappings", e))?;
    let mut edits = std::collections::BTreeMap::new();
    for (src, value) in [(old_ref, None), (new_ref, Some(tip))] {
        for mapping in remote.refspecs().filter(|m| {
            m.direction() == git2::Direction::Fetch && m.dst().is_some() && m.src_matches(src)
        }) {
            let name = mapping
                .transform(src)
                .map_err(|e| wrap_git2_error("map tracking reference", e))?;
            if let Some(name) = name.as_str().filter(|n| n.starts_with("refs/remotes/")) {
                edits.insert(name.to_owned(), value);
            }
        }
    }
    for name in fetch_updates.iter().filter_map(|m| m.tracking_ref.as_ref()) {
        edits.insert(name.clone(), Some(tip));
    }
    let mut tracking = service
        .repo
        .transaction()
        .map_err(|e| wrap_git2_error("start tracking ref rename", e))?;
    for (name, value) in edits {
        tracking
            .lock_ref(&name)
            .map_err(|e| wrap_git2_error("lock tracking ref for rename", e))?;
        let actual = match service.repo.refname_to_id(&name) {
            Ok(oid) => Some(oid),
            Err(e) if e.code() == git2::ErrorCode::NotFound => None,
            Err(e) => return Err(wrap_git2_error("inspect tracking ref", e)),
        };
        if actual.is_some_and(|id| id != tip) {
            return Err(GitError::Other(format!(
                "tracking ref '{name}' changed before the rename"
            )));
        }
        if actual != value {
            match value {
                Some(id) => tracking.set_target(&name, id, None, "rename remote branch"),
                None => tracking.remove(&name),
            }
            .map_err(|e| wrap_git2_error("prepare tracking ref rename", e))?;
        }
    }
    Ok(tracking)
}

fn prepare_rename_config(
    service: &GitService,
    remote_name: &str,
    new_ref: &str,
    updates: &[FetchSpecUpdate],
    tracking_locals: &[String],
) -> Result<Option<super::config_edit::LocalConfigEdit>, GitError> {
    if updates.is_empty() && tracking_locals.is_empty() {
        return Ok(None);
    }
    let staged = super::config_edit::LocalConfigEdit::begin(&service.repo)?;
    for update in updates {
        let mut command = std::process::Command::new("git");
        command
            .current_dir(command_dir(&service.repo)?)
            .args(["config", "--file"])
            .arg(staged.path())
            .args([
                "--fixed-value",
                "--replace-all",
                &format!("remote.{remote_name}.fetch"),
                &update.replacement,
                &update.original,
            ]);
        let out =
            super::process::capture_program(command, "prepare renamed branch fetch mapping", None)?;
        if !out.status.success() {
            return Err(GitError::Other(process_output_detail(&out)));
        }
    }
    let mut config =
        git2::Config::open(staged.path()).map_err(|e| wrap_git2_error("open staged config", e))?;
    for local in tracking_locals {
        config
            .set_str(&format!("branch.{local}.merge"), new_ref)
            .map_err(|e| wrap_git2_error("prepare renamed upstream", e))?;
    }
    Ok(Some(staged))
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
