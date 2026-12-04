use super::helpers::wrap_git2_error;
use super::GitService;
use crate::services::git_error::GitError;

pub(super) fn ensure_remote_exists(service: &GitService, name: &str) -> Result<(), GitError> {
    if name.trim_ascii().is_empty() {
        return Err(GitError::Other("remote name cannot be empty".into()));
    }
    let names = service
        .repo
        .remotes()
        .map_err(|e| wrap_git2_error("list remotes", e))?;
    if names.iter().flatten().any(|entry| entry == name) {
        Ok(())
    } else {
        Err(GitError::Other(format!("remote '{name}' does not exist")))
    }
}

pub(super) fn add_remote(
    service: &mut GitService,
    name: &str,
    pull_url: &str,
    push_url: &str,
) -> Result<(), GitError> {
    let name = name.trim_ascii();
    let pull_url = pull_url.trim();
    let push_url = push_url.trim();

    if name.is_empty() {
        return Err(GitError::Other("remote name cannot be empty".to_string()));
    }
    if pull_url.is_empty() {
        return Err(GitError::Other("pull URL cannot be empty".to_string()));
    }

    if service.list_remotes().iter().any(|remote| remote == name) {
        return Err(GitError::Other(format!(
            "a remote named '{}' already exists",
            name
        )));
    }

    service
        .repo
        .remote(name, pull_url)
        .map_err(|e| wrap_git2_error(&format!("add remote '{name}'"), e))?;

    if !push_url.is_empty() && push_url != pull_url {
        service
            .repo
            .remote_set_pushurl(name, Some(push_url))
            .map_err(|e| wrap_git2_error("set push URL", e))?;
    }

    Ok(())
}
