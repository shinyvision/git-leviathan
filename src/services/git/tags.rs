use std::{collections::BTreeSet, time::Duration};

use super::helpers::{command_dir, wrap_git2_error};
use super::process::spawn_git_command_with_timeout;
use super::GitService;
use crate::services::git_error::GitError;

const LIST_REMOTE_TAGS_TIMEOUT: Duration = Duration::from_secs(10);
const PUSH_TAG_TIMEOUT: Duration = Duration::from_secs(300);

pub(super) fn create_tag(
    service: &GitService,
    tag_name: &str,
    target_hash: &str,
) -> Result<(), GitError> {
    let tag_name = tag_name.trim();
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

pub(super) fn delete_tag(service: &GitService, tag_name: &str) -> Result<(), GitError> {
    service
        .repo
        .tag_delete(tag_name)
        .map_err(|e| wrap_git2_error(&format!("delete tag '{tag_name}'"), e))
}

pub(super) fn push_tag(
    service: &GitService,
    remote_name: &str,
    tag_name: &str,
) -> Result<(), GitError> {
    let repo_dir = command_dir(&service.repo)?;
    let tag_ref = format!("refs/tags/{tag_name}");
    let id = service
        .repo
        .refname_to_id(&tag_ref)
        .map_err(|e| wrap_git2_error("resolve tag to push", e))?;
    let refspec = format!("{id}:{tag_ref}");
    let output = spawn_git_command_with_timeout(
        &repo_dir,
        &["push", "--", remote_name, &refspec],
        "push tag",
        PUSH_TAG_TIMEOUT,
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(GitError::Other(if stderr.is_empty() {
            "git push tag failed".to_string()
        } else {
            stderr
        }));
    }
    Ok(())
}

pub(super) fn delete_remote_tag(
    service: &GitService,
    remote_name: &str,
    tag_name: &str,
) -> Result<(), GitError> {
    let repo_dir = command_dir(&service.repo)?;
    let refspec = format!(":refs/tags/{}", tag_name);
    let output = spawn_git_command_with_timeout(
        &repo_dir,
        &["push", "--", remote_name, &refspec],
        "push delete tag",
        PUSH_TAG_TIMEOUT,
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(GitError::Other(if stderr.is_empty() {
            "git delete remote tag failed".to_string()
        } else {
            stderr
        }));
    }
    Ok(())
}

/// Tags present on any push destination and those present on every one.
#[derive(Clone, Debug, Default)]
pub struct RemoteTags {
    pub present: BTreeSet<String>,
    pub complete: BTreeSet<String>,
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
        let tags = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                line.split_once('\t')?
                    .1
                    .strip_prefix("refs/tags/")
                    .map(str::to_owned)
            })
            .collect::<BTreeSet<_>>();
        if i == 0 {
            result.complete = tags.clone();
        } else {
            result.complete.retain(|tag| tags.contains(tag));
        }
        result.present.extend(tags);
    }
    Ok(result)
}
