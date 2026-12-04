use git2::BranchType;

use crate::services::{RepoRef, RepoRefKind};

use super::GitService;

pub(super) fn split_tracking_ref<'a>(
    name: &'a str,
    remotes: Option<&git2::string_array::StringArray>,
) -> Option<(&'a str, &'a str)> {
    let owner = remotes
        .into_iter()
        .flat_map(|list| list.iter().flatten())
        .filter(|remote| {
            name.strip_prefix(remote)
                .is_some_and(|tail| tail.starts_with('/'))
        })
        .max_by_key(|remote| remote.len());
    match owner {
        Some(remote) => Some((&name[..remote.len()], &name[remote.len() + 1..])),
        None => name.split_once('/'),
    }
}

pub(super) fn load_refs(service: &GitService) -> Vec<RepoRef> {
    let mut refs = Vec::new();

    if let Ok(branches) = service.repo.branches(Some(BranchType::Local)) {
        for branch_result in branches.flatten() {
            let (branch, _) = branch_result;
            let name = match branch.name() {
                Ok(Some(name)) => name.to_string(),
                _ => continue,
            };
            let target_hash = match branch.get().peel_to_commit() {
                Ok(commit) => commit.id().to_string(),
                Err(_) => continue,
            };

            refs.push(RepoRef {
                name: name.clone(),
                kind: RepoRefKind::LocalBranch,
                target_hash,
                remote_name: None,
                is_current: branch.is_head(),
                upstream_ref: branch
                    .upstream()
                    .ok()
                    .and_then(|up| up.name().ok().flatten().map(|s| s.to_string())),
            });
        }
    }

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
            let target_hash = match branch.get().peel_to_commit() {
                Ok(commit) => commit.id().to_string(),
                Err(_) => continue,
            };

            let (remote_name, name) = split_tracking_ref(&full_name, remotes.as_ref())
                .map(|(owner, branch)| (Some(owner.to_owned()), branch.to_owned()))
                .unwrap_or((None, full_name));

            refs.push(RepoRef {
                name,
                kind: RepoRefKind::RemoteBranch,
                target_hash,
                remote_name,
                is_current: false,
                upstream_ref: None,
            });
        }
    }

    let mut raw_tag_refs = Vec::new();
    let _ = service.repo.tag_foreach(|_oid, name_bytes| {
        if let Ok(name) = std::str::from_utf8(name_bytes) {
            raw_tag_refs.push(name.to_string());
        }
        true
    });

    for full_name in raw_tag_refs {
        let target_hash = match service
            .repo
            .find_reference(&full_name)
            .ok()
            .and_then(|reference| reference.peel_to_commit().ok())
        {
            Some(commit) => commit.id().to_string(),
            None => continue,
        };

        refs.push(RepoRef {
            name: full_name
                .strip_prefix("refs/tags/")
                .unwrap_or(&full_name)
                .to_string(),
            kind: RepoRefKind::Tag,
            target_hash,
            remote_name: None,
            is_current: false,
            upstream_ref: None,
        });
    }

    refs
}
