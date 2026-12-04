use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use super::helpers::{command_dir, wrap_git2_error};
use super::process::spawn_git_command_with_timeout;
use super::GitService;
use crate::services::git_error::GitError;

const LIST_REMOTE_TAGS_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn create_tag(
    service: &GitService,
    tag_name: &str,
    target_hash: &str,
) -> Result<(), GitError> {
    let tag_name = tag_name.trim_ascii();
    if tag_name.is_empty() {
        return Err(GitError::Other("tag name is empty".to_string()));
    }
    let oid = git2::Oid::from_str(target_hash)
        .map_err(|e| GitError::Other(format!("invalid commit hash: {e}")))?;
    let obj = service
        .repo
        .find_object(oid, None)
        .map_err(|e| wrap_git2_error(&format!("find commit object {oid}"), e))?;
    service
        .repo
        .tag_lightweight(tag_name, &obj, false)
        .map(|_| ())
        .map_err(|e| wrap_git2_error(&format!("create tag '{tag_name}'"), e))
}

pub(super) fn delete_tag(
    service: &GitService,
    tag_name: &str,
    remotes: &[String],
) -> Result<(), GitError> {
    let name = format!("refs/tags/{tag_name}");
    let mut tx = service
        .repo
        .transaction()
        .map_err(|e| wrap_git2_error("start tag deletion", e))?;
    tx.lock_ref(&name)
        .map_err(|e| wrap_git2_error("lock tag before deletion", e))?;
    service
        .repo
        .find_reference(&name)
        .map_err(|e| wrap_git2_error("find tag to delete", e))?;
    tx.remove(&name)
        .map_err(|e| wrap_git2_error("prepare tag deletion", e))?;
    super::remote_refs::change_servers(service, remotes, Some(&name), None, None)?;
    tx.commit()
        .map_err(|e| wrap_git2_error("delete local tag", e))
}

pub(super) fn push_tag(
    service: &GitService,
    remote_name: &str,
    tag_name: &str,
) -> Result<git2::Oid, GitError> {
    let name = format!("refs/tags/{tag_name}");
    let id = service.tag_object_id(tag_name)?;
    super::remote_refs::change_servers(
        service,
        &[remote_name.to_owned()],
        None,
        Some(&name),
        Some(id),
    )?;
    Ok(id)
}

/// Names present anywhere, and exact tag object IDs shared by every destination.
#[derive(Clone, Debug, Default)]
pub struct RemoteTags {
    pub present: BTreeSet<String>,
    pub common_tips: BTreeMap<String, git2::Oid>,
}

pub(super) fn list_remote_tags(
    service: &GitService,
    remote_name: &str,
) -> Result<RemoteTags, GitError> {
    let dir = command_dir(&service.repo)?;
    let urls = spawn_git_command_with_timeout(
        &dir,
        &["remote", "get-url", "--push", "--all", "--", remote_name],
        "resolve tag push destinations",
        LIST_REMOTE_TAGS_TIMEOUT,
    )?;
    if !urls.status.success() {
        return Err(GitError::Other(super::helpers::process_output_detail(
            &urls,
        )));
    }
    let urls = std::str::from_utf8(&urls.stdout)
        .map_err(|_| GitError::Other("tag destination URL is not UTF-8".into()))?;
    let mut result = RemoteTags::default();
    for (i, url) in urls
        .lines()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .enumerate()
    {
        let output = spawn_git_command_with_timeout(
            &dir,
            &["ls-remote", "--refs", "--tags", "--", url],
            "ls-remote --tags",
            LIST_REMOTE_TAGS_TIMEOUT,
        )?;
        if !output.status.success() {
            return Err(GitError::Other(super::helpers::process_output_detail(
                &output,
            )));
        }
        let tags: BTreeMap<_, _> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let (oid, name) = line.split_once('\t')?;
                Some((
                    name.strip_prefix("refs/tags/")?.to_owned(),
                    git2::Oid::from_str(oid).ok()?,
                ))
            })
            .collect();
        result.present.extend(tags.keys().cloned());
        if i == 0 {
            result.common_tips = tags;
        } else {
            result
                .common_tips
                .retain(|name, oid| tags.get(name) == Some(oid));
        }
    }
    Ok(result)
}
