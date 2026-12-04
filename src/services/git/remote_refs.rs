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
    let tracking_locals = local_branches_tracking(service, &tracking_ref)?;
    let staged = prepare_rename_config(
        service,
        &remote_name,
        &new_ref,
        &fetch_updates,
        &tracking_locals,
    )?;
    let tracking = prepare_tracking_refs(
        service,
        &remote_name,
        &old_ref,
        Some(&new_ref),
        tip,
        &fetch_updates,
    )?;
    change_servers(
        service,
        &[remote_name],
        Some(&old_ref),
        Some(&new_ref),
        Some(tip),
    )?;
    tracking
        .commit()
        .map_err(|e| wrap_git2_error("publish renamed tracking refs", e))?;
    if let Some(config) = staged {
        config.publish()?;
    }
    Ok(())
}

pub(super) fn delete(
    service: &GitService,
    remote: &str,
    head_ref: &str,
    tip: git2::Oid,
) -> Result<(), GitError> {
    let tracking = prepare_tracking_refs(service, remote, head_ref, None, tip, &[])?;
    change_servers(
        service,
        &[remote.to_owned()],
        Some(head_ref),
        None,
        Some(tip),
    )
    .map_err(|e| GitError::RemoteDeleteFailed {
        remote: remote.to_owned(),
        branch: head_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(head_ref)
            .to_owned(),
        reason: e.to_string(),
    })?;
    tracking
        .commit()
        .map_err(|e| wrap_git2_error("publish deleted tracking refs", e))
}

struct Destination {
    url: String,
    push_to: String,
}

pub(super) fn change_servers(
    service: &GitService,
    remotes: &[String],
    old_ref: Option<&str>,
    new_ref: Option<&str>,
    expected: Option<git2::Oid>,
) -> Result<(), GitError> {
    let dir = command_dir(&service.repo)?;
    let mut endpoints = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for remote in remotes {
        let urls = super::push::remote_urls(service, remote, true)?;
        let named = urls.len() == 1;
        for url in urls {
            if seen.insert(url.clone()) {
                let push_to = if named { remote.clone() } else { url.clone() };
                endpoints.push(Destination { url, push_to });
            }
        }
    }
    if let [server] = endpoints.as_slice() {
        let result = push_change(&dir, &server.push_to, old_ref, new_ref, expected);
        if let (Err(_), Some(name), None) = (&result, old_ref, new_ref) {
            // A stale local row may refer to a branch already deleted on the server.
            // Git distinguishes an absent advertised ref (exit 2) from transport errors.
            let check = spawn_git_command_with_timeout(
                &dir,
                &[
                    "ls-remote",
                    "--refs",
                    "--exit-code",
                    "--",
                    &server.url,
                    name,
                ],
                "check deleted remote reference",
                std::time::Duration::from_secs(30),
            );
            if check.is_ok_and(|out| out.status.code() == Some(2)) {
                return Ok(());
            }
        }
        return result;
    }
    let mut pending = Vec::new();
    for server in endpoints {
        let mut args = vec!["ls-remote", "--refs", "--", &server.url];
        args.extend(old_ref);
        args.extend(new_ref);
        let out = spawn_git_command_with_timeout(
            &dir,
            &args,
            "check remote reference",
            std::time::Duration::from_secs(300),
        )?;
        if !out.status.success() {
            return Err(GitError::Other(process_output_detail(&out)));
        }
        let listing = String::from_utf8_lossy(&out.stdout);
        let refs: std::collections::HashMap<_, _> = listing
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .map(|(id, name)| (name, id))
            .collect();
        let lookup = |name| -> Result<Option<git2::Oid>, GitError> {
            refs.get(name)
                .map(|id| {
                    git2::Oid::from_str(id)
                        .map_err(|e| wrap_git2_error("read advertised reference", e))
                })
                .transpose()
        };
        let old = old_ref.map(lookup).transpose()?.flatten();
        let new = new_ref.map(lookup).transpose()?.flatten();
        if old.is_none() && new == expected.filter(|_| new_ref.is_some()) {
            continue;
        }
        if new.is_some()
            || (old_ref.is_some() && (old.is_none() || expected.is_some_and(|id| old != Some(id))))
        {
            return Err(GitError::Other(format!(
                "a push destination has a different revision for '{}'. Refresh before retrying.",
                old_ref.or(new_ref).unwrap_or_default()
            )));
        }
        let tip = old
            .or(expected)
            .ok_or_else(|| GitError::Other("missing object for remote update".into()))?;
        pending.push((server, tip));
    }
    for (index, (server, tip)) in pending.iter().enumerate() {
        if let Err(failure) = push_change(&dir, &server.push_to, old_ref, new_ref, Some(*tip)) {
            let mut outstanding = 0;
            for (applied, original) in pending[..index].iter().rev() {
                if push_change(&dir, &applied.push_to, new_ref, old_ref, Some(*original)).is_err() {
                    outstanding += 1;
                }
            }
            let detail = if outstanding > 0 {
                format!("The change remains applied at {outstanding} of the destinations. Retry to finish.")
            } else if index > 0 {
                "Earlier pushes in this attempt were rolled back.".to_owned()
            } else {
                "The operation can be retried.".to_owned()
            };
            return Err(GitError::Other(format!("{failure}. {detail}")));
        }
    }
    Ok(())
}

fn push_change(
    dir: &str,
    destination: &str,
    old: Option<&str>,
    new: Option<&str>,
    tip: Option<git2::Oid>,
) -> Result<(), GitError> {
    let mut args = vec!["push".to_owned()];
    if old.is_some() && new.is_some() {
        args.push("--atomic".into());
    }
    if let (Some(name), Some(id)) = (old, tip) {
        args.push(format!("--force-with-lease={name}:{id}"));
    }
    if let Some(name) = new {
        args.push(format!("--force-with-lease={name}:"));
    }
    args.extend(["--".to_owned(), destination.to_owned()]);
    if let (Some(name), Some(id)) = (new, tip) {
        args.push(format!("{id}:{name}"));
    }
    if let Some(name) = old {
        args.push(format!(":{name}"));
    }
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let out = spawn_git_command_with_timeout(
        dir,
        &args,
        "update remote reference",
        std::time::Duration::from_secs(300),
    )?;
    if out.status.success() {
        Ok(())
    } else {
        Err(GitError::Other(process_output_detail(&out)))
    }
}

fn prepare_tracking_refs<'a>(
    service: &'a GitService,
    remote_name: &str,
    old_ref: &str,
    new_ref: Option<&str>,
    tip: git2::Oid,
    fetch_updates: &[FetchSpecUpdate],
) -> Result<git2::Transaction<'a>, GitError> {
    let remote = service
        .repo
        .find_remote(remote_name)
        .map_err(|e| wrap_git2_error("find remote fetch mappings", e))?;
    let mut edits = std::collections::BTreeMap::new();
    for (src, value) in
        std::iter::once((old_ref, None)).chain(new_ref.map(|name| (name, Some(tip))))
    {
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
        .map_err(|e| wrap_git2_error("start tracking ref update", e))?;
    for (name, value) in edits {
        tracking
            .lock_ref(&name)
            .map_err(|e| wrap_git2_error("lock tracking ref for update", e))?;
        let actual = match service.repo.refname_to_id(&name) {
            Ok(oid) => Some(oid),
            Err(e) if e.code() == git2::ErrorCode::NotFound => None,
            Err(e) => return Err(wrap_git2_error("inspect tracking ref", e)),
        };
        if actual.is_some_and(|id| id != tip) {
            return Err(GitError::Other(format!(
                "tracking ref '{name}' changed before the remote update"
            )));
        }
        if actual != value {
            match value {
                Some(id) => tracking.set_target(&name, id, None, "rename remote branch"),
                None => tracking.remove(&name),
            }
            .map_err(|e| wrap_git2_error("prepare tracking ref update", e))?;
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
